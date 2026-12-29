//! Reads Microsoft cabinet (CAB) files, the archives that Windows Installer
//! packages embed their files in. See [MS-CAB].
//!
//! The data of a cabinet is split into folders, each one compressed stream
//! of data blocks. A file is a byte range of the data of one folder. Reading
//! files in the order they appear decodes each folder once; going back to an
//! earlier offset decodes the folder again from its start.
//!
//! [MS-CAB]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-cab/

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};

use jdx_err::{Result, bail};
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};

const SIGNATURE: &[u8] = b"MSCF";
const FLAG_PREV_CABINET: u16 = 0x1;
const FLAG_NEXT_CABINET: u16 = 0x2;
const FLAG_RESERVE_PRESENT: u16 = 0x4;
/// The most data a block unpacks to. MSZIP and LZX both work in 32 KiB chunks.
const MAX_BLOCK_LEN: usize = 0x8000;
/// How far back a deflate match can reach, and so how much of the previous
/// MSZIP block the next one can refer to.
const DEFLATE_WINDOW: usize = 0x8000;
/// The file name attribute that says the name is UTF-8.
const ATTR_NAME_IS_UTF: u16 = 0x80;

/// The table of contents of a cabinet held in memory.
pub(super) struct Cabinet {
    pub folders: Vec<Folder>,
    pub files: Vec<CabFile>,
    /// Bytes reserved for the application in each data block header.
    data_reserve: usize,
}

pub(super) struct Folder {
    /// Offset of the folder's first data block in the cabinet.
    first_block: usize,
    blocks: u16,
    compression: Compression,
}

#[derive(Debug, Clone, Copy)]
enum Compression {
    None,
    MsZip,
    Lzx(lzxd::WindowSize),
}

pub(super) struct CabFile {
    pub name: String,
    pub folder: u16,
    /// Offset of the file's data in the uncompressed data of its folder.
    pub offset: u64,
    pub size: u64,
    /// MS-DOS date and time, local time by convention.
    pub date: u16,
    pub time: u16,
}

/// A bounds-checked little-endian reader over a byte slice.
struct Bytes<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bytes<'a> {
    fn at(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let Some(bytes) = self
            .pos
            .checked_add(n)
            .and_then(|end| self.data.get(self.pos..end))
        else {
            bail!("cabinet is truncated");
        };
        self.pos += n;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    /// A NUL-terminated string, without the NUL.
    fn cstr(&mut self) -> Result<&'a [u8]> {
        let rest = self.data.get(self.pos..).unwrap_or_default();
        let Some(len) = rest.iter().position(|b| *b == 0) else {
            bail!("cabinet is truncated");
        };
        let s = self.take(len)?;
        self.pos += 1;
        Ok(s)
    }
}

impl Cabinet {
    pub fn parse(data: &[u8]) -> Result<Self> {
        let mut r = Bytes::at(data, 0);
        if r.take(4)? != SIGNATURE {
            bail!("not a cabinet file");
        }
        r.u32()?; // reserved
        r.u32()?; // size of the cabinet
        r.u32()?; // reserved
        let files_offset = r.u32()? as usize;
        r.u32()?; // reserved
        r.u16()?; // format version
        let folder_count = r.u16()?;
        let file_count = r.u16()?;
        let flags = r.u16()?;
        r.u16()?; // id of the cabinet set
        r.u16()?; // index in the set
        if flags & (FLAG_PREV_CABINET | FLAG_NEXT_CABINET) != 0 {
            bail!("cabinet continues in another cabinet, which is not supported");
        }
        let (folder_reserve, data_reserve) = if flags & FLAG_RESERVE_PRESENT != 0 {
            let header_reserve = r.u16()?;
            let folder_reserve = r.u8()?;
            let data_reserve = r.u8()?;
            r.take(header_reserve.into())?;
            (folder_reserve.into(), data_reserve.into())
        } else {
            (0, 0)
        };

        let mut folders = Vec::with_capacity(folder_count.into());
        for _ in 0..folder_count {
            let first_block = r.u32()? as usize;
            let blocks = r.u16()?;
            let compression = Compression::from_bits(r.u16()?)?;
            r.take(folder_reserve)?;
            folders.push(Folder {
                first_block,
                blocks,
                compression,
            });
        }

        let mut r = Bytes::at(data, files_offset);
        let mut files = Vec::with_capacity(file_count.into());
        for _ in 0..file_count {
            let size = r.u32()?.into();
            let offset = r.u32()?.into();
            let folder = r.u16()?;
            let date = r.u16()?;
            let time = r.u16()?;
            let attributes = r.u16()?;
            let name = r.cstr()?;
            let name = if attributes & ATTR_NAME_IS_UTF != 0 {
                String::from_utf8_lossy(name).into_owned()
            } else {
                // Windows Installer names files in its cabinets by the keys of
                // its File table, which are ASCII identifiers.
                name.iter().map(|b| char::from(*b)).collect()
            };
            if usize::from(folder) >= folders.len() {
                // 0xFFFD..=0xFFFF mark a file that continues from or into
                // another cabinet.
                bail!("cabinet file {name} is not in a folder of this cabinet");
            }
            files.push(CabFile {
                name,
                folder,
                offset,
                size,
                date,
                time,
            });
        }
        Ok(Self {
            folders,
            files,
            data_reserve,
        })
    }

    pub fn folder_reader<'a>(
        &'a self,
        data: &'a [u8],
        folder: u16,
        budget: &'a AtomicU64,
        limit: u64,
    ) -> FolderReader<'a> {
        let folder = &self.folders[usize::from(folder)];
        FolderReader {
            data,
            folder,
            data_reserve: self.data_reserve,
            budget,
            limit,
            decoder: Decoder::new(folder.compression),
            next_block: 0,
            next_block_pos: folder.first_block,
            block_start: 0,
            block: Vec::new(),
        }
    }
}

impl Compression {
    fn from_bits(bits: u16) -> Result<Self> {
        Ok(match bits & 0x000f {
            0 => Compression::None,
            1 => Compression::MsZip,
            2 => bail!("cabinet uses Quantum compression, which is not supported"),
            3 => {
                use lzxd::WindowSize::*;
                Compression::Lzx(match (bits >> 8) & 0x1f {
                    15 => KB32,
                    16 => KB64,
                    17 => KB128,
                    18 => KB256,
                    19 => KB512,
                    20 => MB1,
                    21 => MB2,
                    bits => bail!("cabinet has an invalid LZX window of 2^{bits} bytes"),
                })
            }
            kind => bail!("cabinet has an unknown compression type {kind}"),
        })
    }
}

enum Decoder {
    None,
    /// The last [`DEFLATE_WINDOW`] bytes decoded, which the next block's
    /// matches may refer to.
    MsZip(Vec<u8>),
    Lzx(Box<lzxd::Lzxd>),
}

impl Decoder {
    fn new(compression: Compression) -> Self {
        match compression {
            Compression::None => Decoder::None,
            Compression::MsZip => Decoder::MsZip(Vec::with_capacity(DEFLATE_WINDOW)),
            Compression::Lzx(window) => Decoder::Lzx(Box::new(lzxd::Lzxd::new(window))),
        }
    }

    fn decode(&mut self, data: &[u8], len: usize, out: &mut Vec<u8>) -> Result<()> {
        out.clear();
        match self {
            Decoder::None => {
                if data.len() != len {
                    bail!("cabinet has an uncompressed block of the wrong size");
                }
                out.extend_from_slice(data);
            }
            Decoder::MsZip(history) => {
                // Each block is a whole deflate stream behind a "CK" signature,
                // whose matches can reach back into the block before it.
                let Some(data) = data.strip_prefix(b"CK") else {
                    bail!("cabinet has an MSZIP block without its signature");
                };
                let start = history.len();
                let mut buf = std::mem::take(history);
                buf.resize(start + len, 0);
                let (status, _, written) = decompress(
                    &mut DecompressorOxide::new(),
                    data,
                    &mut buf,
                    start,
                    inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
                );
                if status != TINFLStatus::Done || written != len {
                    bail!("cabinet has a corrupt MSZIP block ({status:?})");
                }
                out.extend_from_slice(&buf[start..]);
                buf.drain(..buf.len().saturating_sub(DEFLATE_WINDOW));
                *history = buf;
            }
            Decoder::Lzx(lzx) => {
                let decoded = lzx
                    .decompress_next(data, len)
                    .map_err(|err| jdx_err::err!("cabinet has a corrupt LZX block: {err}"))?;
                out.extend_from_slice(decoded);
            }
        }
        Ok(())
    }
}

/// The checksum of a data block, [MS-CAB] 2.6: the XOR of `data` as
/// little-endian 32-bit words, starting from `seed`. Up to three bytes left
/// over make one more word, the first of them its most significant byte. A
/// block's checksum is that of its data, then of its sizes and reserved bytes.
fn checksum(data: &[u8], seed: u32) -> u32 {
    let (words, rest) = data.as_chunks::<4>();
    let sum = words
        .iter()
        .fold(seed, |sum, word| sum ^ u32::from_le_bytes(*word));
    let tail = rest
        .iter()
        .fold(0, |tail, byte| (tail << 8) | u32::from(*byte));
    sum ^ tail
}

/// Takes `n` bytes from `budget`, or nothing if it has fewer left.
fn take_from_budget(budget: &AtomicU64, n: u64) -> Option<()> {
    let mut left = budget.load(Ordering::Relaxed);
    loop {
        let rest = left.checked_sub(n)?;
        match budget.compare_exchange_weak(left, rest, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(()),
            Err(actual) => left = actual,
        }
    }
}

/// Decodes the data of one folder, block by block.
pub(super) struct FolderReader<'a> {
    data: &'a [u8],
    folder: &'a Folder,
    data_reserve: usize,
    /// Bytes left that decoding may produce, shared by every folder of a package.
    budget: &'a AtomicU64,
    limit: u64,
    decoder: Decoder,
    next_block: u16,
    next_block_pos: usize,
    /// Offset in the folder's data at which `block` starts.
    block_start: u64,
    block: Vec<u8>,
}

impl FolderReader<'_> {
    /// Writes `len` bytes of the folder's data, starting at `offset`, to `out`.
    pub fn copy_range(&mut self, offset: u64, len: u64, out: &mut impl Write) -> Result<()> {
        if offset < self.block_start {
            self.rewind();
        }
        let end = offset.saturating_add(len);
        let mut pos = offset;
        while pos < end {
            let block_end = self.block_start + self.block.len() as u64;
            if pos >= block_end {
                if !self.next_block()? {
                    bail!("cabinet file data extends past the end of its folder");
                }
                continue;
            }
            let from = (pos - self.block_start) as usize;
            let to = (end.min(block_end) - self.block_start) as usize;
            out.write_all(&self.block[from..to])?;
            pos = self.block_start + to as u64;
        }
        Ok(())
    }

    fn rewind(&mut self) {
        self.decoder = Decoder::new(self.folder.compression);
        self.next_block = 0;
        self.next_block_pos = self.folder.first_block;
        self.block_start = 0;
        self.block.clear();
    }

    /// Decodes the next block into `block`. False after the last one.
    fn next_block(&mut self) -> Result<bool> {
        if self.next_block == self.folder.blocks {
            return Ok(false);
        }
        let mut r = Bytes::at(self.data, self.next_block_pos);
        let expected = r.u32()?;
        let header_pos = r.pos;
        let packed_len = r.u16()?;
        let len = usize::from(r.u16()?);
        r.take(self.data_reserve)?;
        let header = &self.data[header_pos..r.pos];
        let packed = r.take(packed_len.into())?;
        // Zero means the block has no checksum.
        if expected != 0 && checksum(header, checksum(packed, 0)) != expected {
            bail!("cabinet has a data block that fails its checksum");
        }
        if len > MAX_BLOCK_LEN {
            bail!("cabinet has a data block that unpacks to more than {MAX_BLOCK_LEN} bytes");
        }
        take_from_budget(self.budget, len as u64)
            .ok_or_else(|| super::extract_limit_error(self.limit))?;
        self.block_start += self.block.len() as u64;
        let mut block = std::mem::take(&mut self.block);
        self.decoder.decode(packed, len, &mut block)?;
        self.block = block;
        self.next_block += 1;
        self.next_block_pos = r.pos;
        Ok(true)
    }
}
