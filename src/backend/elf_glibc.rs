//! The glibc version an installed binary needs from the host.

use std::path::Path;

use object::Endianness;
use object::elf::{FileHeader32, FileHeader64, VER_FLG_WEAK};
use object::read::ReadCache;
use object::read::elf::FileHeader;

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

fn required<Elf: FileHeader<Endian = Endianness>>(
    data: &ReadCache<std::fs::File>,
) -> Option<String> {
    let header = Elf::parse(data).ok()?;
    let endian = header.endian().ok()?;
    let sections = header.sections(endian, data).ok()?;
    let (mut verneeds, strings_index) = sections.gnu_verneed(endian, data).ok()??;
    let strings = sections.strings(endian, data, strings_index).ok()?;
    let mut newest: Option<(Vec<u32>, String)> = None;
    while let Ok(Some((_, mut auxes))) = verneeds.next() {
        while let Ok(Some(aux)) = auxes.next() {
            if aux.vna_flags.get(endian).contains(VER_FLG_WEAK) {
                continue;
            }
            let Some(version) = aux
                .name(endian, strings)
                .ok()
                .and_then(|name| std::str::from_utf8(name).ok())
                .and_then(|name| name.strip_prefix("GLIBC_"))
            else {
                continue;
            };
            let Some(numbers) = numbers(version) else {
                continue;
            };
            if newest.as_ref().is_none_or(|(n, _)| numbers > *n) {
                newest = Some((numbers, version.to_string()));
            }
        }
    }
    newest.map(|(_, version)| version)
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

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn reads_the_requirement_of_a_dynamic_binary() {
        let needed = required_glibc(&std::env::current_exe().unwrap()).unwrap();
        assert!(needed.starts_with("2."), "{needed}");
    }
}
