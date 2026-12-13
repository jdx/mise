//! The glibc version an installed binary needs from the host.

use std::path::Path;

use object::Endianness;
use object::elf::{self, FileHeader32, FileHeader64, VER_FLG_WEAK};
use object::read::elf::{Dyn, FileHeader, ProgramHeader};
use object::read::{ReadCache, ReadRef};

/// The newest `GLIBC_x.y` that the loader insists on before it starts `path`, or
/// `None` for anything that is not a dynamically linked glibc ELF file.
///
/// Weak version needs are skipped: the loader starts the program without them,
/// which is how Rust builds use newer symbols where the host happens to have them.
pub(crate) fn required_glibc(path: &Path) -> Option<String> {
    let data = ReadCache::new(std::fs::File::open(path).ok()?);
    required::<FileHeader64<Endianness>>(&data)
        .or_else(|| required::<FileHeader32<Endianness>>(&data))
}

/// Follows `DT_VERNEED` from the program headers, as the loader does, so that a
/// file without section headers is read too.
fn required<Elf: FileHeader<Endian = Endianness>>(
    data: &ReadCache<std::fs::File>,
) -> Option<String> {
    let header = Elf::parse(data).ok()?;
    let endian = header.endian().ok()?;
    let segments = header.program_headers(endian, data).ok()?;
    let dynamic = segments
        .iter()
        .find_map(|segment| segment.dynamic(endian, data).ok().flatten())?;
    let entry = |tag| {
        dynamic
            .iter()
            .take_while(|d| d.d_tag(endian) != elf::DT_NULL)
            .find(|d| d.d_tag(endian) == tag)
            .map(|d| -> u64 { d.d_val(endian).into() })
    };
    // Dynamic entries hold addresses in memory; the loaded segments say where
    // those are in the file.
    let offset_of = |address: u64| {
        segments
            .iter()
            .filter(|segment| segment.p_type(endian) == elf::PT_LOAD)
            .find_map(|segment| {
                let into = address.checked_sub(segment.p_vaddr(endian).into())?;
                (into < segment.p_filesz(endian).into())
                    .then(|| into.checked_add(segment.p_offset(endian).into()))?
            })
    };
    let strings = offset_of(entry(elf::DT_STRTAB)?)?;
    let strings_end = strings.checked_add(entry(elf::DT_STRSZ)?)?;
    let mut offset = offset_of(entry(elf::DT_VERNEED)?)?;
    let mut newest: Option<(Vec<u32>, String)> = None;
    // Both chains are linked by forward offsets from an untrusted file: each
    // step either moves on or ends the walk.
    for _ in 0..entry(elf::DT_VERNEEDNUM)? {
        let need: &elf::Verneed<Endianness> = data.read_at(offset).ok()?;
        let mut aux_offset = offset.checked_add(need.vn_aux.get(endian).into())?;
        for _ in 0..need.vn_cnt.get(endian) {
            let aux: &elf::Vernaux<Endianness> = data.read_at(aux_offset).ok()?;
            let name = strings.checked_add(aux.vna_name.get(endian).into())?;
            let version = data
                .read_bytes_at_until(name..strings_end, 0)
                .ok()
                .and_then(|name| std::str::from_utf8(name).ok())
                .and_then(|name| name.strip_prefix("GLIBC_"))
                .and_then(release_of);
            if let Some(version) = version
                && !aux.vna_flags.get(endian).contains(VER_FLG_WEAK)
                && let Some(numbers) = numbers(version)
                && newest.as_ref().is_none_or(|(n, _)| numbers > *n)
            {
                newest = Some((numbers, version.to_string()));
            }
            match aux.vna_next.get(endian) {
                0 => break,
                next => aux_offset = aux_offset.checked_add(next.into())?,
            }
        }
        match need.vn_next.get(endian) {
            0 => break,
            next => offset = offset.checked_add(next.into())?,
        }
    }
    newest.map(|(_, version)| version)
}

/// The release that provides a version node. Most nodes are named after it;
/// `ABI_DT_RELR` marks a loader feature that arrived in glibc 2.36.
fn release_of(node: &str) -> Option<&str> {
    match node {
        "ABI_DT_RELR" => Some("2.36"),
        _ => numbers(node).map(|_| node),
    }
}

/// A glibc release number such as `2.2.5`. `GLIBC_PRIVATE` and the like have none.
fn numbers(version: &str) -> Option<Vec<u32>> {
    version.split('.').map(|part| part.parse().ok()).collect()
}

/// Whether a host with glibc `host` lacks the `needed` version.
pub(crate) fn is_older(host: &str, needed: &str) -> bool {
    matches!((numbers(host), numbers(needed)), (Some(host), Some(needed)) if host < needed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_release_numbers() {
        assert!(is_older("2.31", "2.34"));
        assert!(is_older("2.4", "2.31"));
        assert!(!is_older("2.34", "2.34"));
        assert!(!is_older("2.39", "2.2.5"));
        assert!(!is_older("unknown", "2.34"));
    }

    #[test]
    fn ignores_files_that_are_not_elf() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("script");
        std::fs::write(&script, "#!/bin/sh\necho GLIBC_2.99\n").unwrap();
        assert_eq!(required_glibc(&script), None);
    }

    #[test]
    fn knows_the_release_behind_a_version_node() {
        assert_eq!(release_of("2.34"), Some("2.34"));
        assert_eq!(release_of("ABI_DT_RELR"), Some("2.36"));
        assert_eq!(release_of("PRIVATE"), None);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn reads_the_requirement_of_a_dynamic_binary() {
        let needed = required_glibc(&std::env::current_exe().unwrap()).unwrap();
        assert!(needed.starts_with("2."), "{needed}");

        // The same answer without a section header table: clear e_shoff, e_shnum
        // and e_shstrndx.
        let mut bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let (shoff, counts) = if cfg!(target_pointer_width = "64") {
            (0x28..0x30, 0x3c..0x40)
        } else {
            (0x20..0x24, 0x30..0x34)
        };
        bytes[shoff].fill(0);
        bytes[counts].fill(0);
        let dir = tempfile::tempdir().unwrap();
        let stripped = dir.path().join("stripped");
        std::fs::write(&stripped, bytes).unwrap();
        assert_eq!(required_glibc(&stripped), Some(needed));
    }
}
