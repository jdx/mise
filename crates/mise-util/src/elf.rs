//! Reading what mise needs to know from an ELF file.

use std::path::{Path, PathBuf};

/// The `PT_INTERP` path of an ELF file, or `None` when the file is not ELF or has
/// no interpreter, which is what a fully static binary looks like.
pub fn interpreter(path: &Path) -> Option<PathBuf> {
    use std::io::{Read, Seek, SeekFrom};

    // Opening a FIFO blocks until something writes to it.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0u8; 64];
    let read = file.read(&mut header).ok()?;
    if read < 52 || !header.starts_with(b"\x7fELF") {
        return None;
    }
    let is_64 = header[4] == 2;
    // Every architecture mise runs on is little-endian, so a big-endian ELF is
    // not a binary this machine can load.
    if header[5] != 1 {
        return None;
    }
    let (phoff, phentsize, phnum) = if is_64 {
        (
            le_u64(&header, 0x20)?,
            usize::from(le_u16(&header, 0x36)?),
            usize::from(le_u16(&header, 0x38)?),
        )
    } else {
        (
            u64::from(le_u32(&header, 0x1c)?),
            usize::from(le_u16(&header, 0x2a)?),
            usize::from(le_u16(&header, 0x2c)?),
        )
    };
    if phentsize == 0 || phnum == 0 {
        return None;
    }
    // A downloaded file is untrusted. Read one program header at a time into a
    // buffer whose size comes from an ELF header field's own width (at most
    // 64 KiB), so no read allocates more than the file can justify, and bound
    // the interpreter by the file's length and the length a path can have.
    let file_len = file.metadata().ok()?.len();
    let mut entry = vec![0u8; phentsize];
    for index in 0..phnum {
        let phdr_offset = phoff.checked_add(u64::try_from(index * phentsize).ok()?)?;
        file.seek(SeekFrom::Start(phdr_offset)).ok()?;
        if file.read_exact(&mut entry).is_err() {
            return None;
        }
        if le_u32(&entry, 0)? != 3 {
            continue; // not PT_INTERP
        }
        let (offset, size) = if is_64 {
            (le_u64(&entry, 8)?, le_u64(&entry, 32)?)
        } else {
            (
                u64::from(le_u32(&entry, 4)?),
                u64::from(le_u32(&entry, 16)?),
            )
        };
        let size = usize::try_from(size).ok()?;
        if size == 0 || size > 4096 || offset.checked_add(size as u64)? > file_len {
            return None;
        }
        let mut buf = vec![0u8; size];
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut buf).ok()?;
        let end = buf.iter().position(|byte| *byte == 0).unwrap_or(buf.len());
        buf.truncate(end);
        return Some(path_from_bytes(buf));
    }
    None
}

/// The loader's path exactly as the kernel will look it up.
#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes).into()
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    String::from_utf8_lossy(&bytes).into_owned().into()
}

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn le_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    bytes
        .get(offset..offset + 8)
        .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::elf64;

    #[test]
    fn test_elf_interpreter_reads_the_loader() {
        let dir = tempfile::tempdir().unwrap();
        let glibc = dir.path().join("glibc");
        std::fs::write(&glibc, elf64(Some("/lib/ld-linux-aarch64.so.1"))).unwrap();
        assert_eq!(
            interpreter(&glibc),
            Some(PathBuf::from("/lib/ld-linux-aarch64.so.1"))
        );

        let static_bin = dir.path().join("static");
        std::fs::write(&static_bin, elf64(None)).unwrap();
        assert_eq!(interpreter(&static_bin), None);

        let script = dir.path().join("script");
        std::fs::write(&script, b"#!/bin/sh\necho hi\n").unwrap();
        assert_eq!(interpreter(&script), None);
        assert_eq!(interpreter(dir.path()), None);
    }

    #[test]
    fn test_elf_interpreter_ignores_a_header_beyond_the_file() {
        let dir = tempfile::tempdir().unwrap();

        // A truncated header that claims more program headers than the file holds.
        let mut truncated = elf64(Some("/system/bin/linker64"));
        truncated.truncate(64 + 8);
        let path = dir.path().join("truncated");
        std::fs::write(&path, &truncated).unwrap();
        assert_eq!(interpreter(&path), None);

        // A program header that points the interpreter past the end of the file.
        let mut runaway = elf64(Some("/system/bin/linker64"));
        runaway[64 + 8..64 + 16].copy_from_slice(&u64::MAX.to_le_bytes());
        let path = dir.path().join("runaway");
        std::fs::write(&path, &runaway).unwrap();
        assert_eq!(interpreter(&path), None);
    }
}
