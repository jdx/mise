//! After a restart of the computer, nothing runs any more that a marker in a Nix store can
//! stand for. So mise saves with each marker which boot of which computer made it, and
//! ignores one of an earlier boot.
//!
//! That needs certainty. A marker counts, as if nothing were saved, unless all of this holds:
//! - It was made on a local disk and is on one now. Only one running kernel at a time uses
//!   such a file system. On a shared one, the program can run on another computer.
//! - The computer has the same identity as the one that made it.
//! - The kernel itself says which boot this is. Some containers put a value of their own in
//!   its place, and most hide the original, so there every marker counts.
//!
//! What was saved is an extended attribute of the marker. An older mise doesn't look at it,
//! and to it the marker is like any other. It goes away together with the marker.
use rustix::fs::{XattrFlags, fgetxattr, fsetxattr};
use std::fs::File;

const NAME: &str = "user.mise.boot";
const VERSION: &str = "v1";

#[derive(Clone, Debug, PartialEq)]
struct Boot {
    id: String,
    computer: String,
}

impl Boot {
    fn new(id: &str, computer: &str) -> Option<Self> {
        (is_uuid(id) && is_computer(computer)).then(|| Self {
            id: id.into(),
            computer: computer.into(),
        })
    }

    fn text(&self) -> String {
        format!("{VERSION} {} {}", self.id, self.computer)
    }

    fn parse(text: &[u8]) -> Option<Self> {
        let mut fields = std::str::from_utf8(text).ok()?.split(' ');
        let known = fields.next()? == VERSION;
        let boot = Self::new(fields.next()?, fields.next()?)?;
        (known && fields.next().is_none()).then_some(boot)
    }
}

/// Save with a new marker which boot this is, if that is certain.
pub(super) fn save(marker: &File) {
    if !is_local(marker) {
        return;
    }
    let Some(boot) = system::boot() else {
        return;
    };
    // Without it the marker only stays longer than it has to.
    if let Err(err) = fsetxattr(marker, NAME, boot.text().as_bytes(), XattrFlags::CREATE) {
        debug!("can't save the boot of a Nix marker: {err}");
    }
}

/// Whether the computer has certainly restarted since `marker` was made.
pub(super) fn restarted_since(marker: &File) -> bool {
    is_over(
        saved(marker).as_deref(),
        system::boot().as_ref(),
        is_local(marker),
    )
}

/// Whether `marker` will not count any more after a restart of the computer, as far as that can
/// be told.
pub(super) fn ends_with_restart(marker: &File) -> bool {
    let saved = saved(marker).and_then(|saved| Boot::parse(&saved));
    is_local(marker) && saved.is_some() && saved == system::boot()
}

fn saved(marker: &File) -> Option<Vec<u8>> {
    let mut saved = [0; 256];
    // One that is longer is an error.
    let length = fgetxattr(marker, NAME, &mut saved[..]).ok()?;
    saved.get(..length).map(<[u8]>::to_vec)
}

fn is_over(saved: Option<&[u8]>, now: Option<&Boot>, local: bool) -> bool {
    let (Some(saved), Some(now)) = (saved.and_then(Boot::parse), now) else {
        return false;
    };
    local && saved.computer == now.computer && saved.id != now.id
}

fn is_hex(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_hexdigit()) && text.bytes().any(|b| b != b'0')
}

fn is_uuid(text: &str) -> bool {
    let parts: Vec<_> = text.split('-').collect();
    parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12]) && is_hex(&parts.concat())
}

/// systemd has "uninitialized" in place of an ID before the first start.
fn is_computer(text: &str) -> bool {
    if cfg!(target_os = "macos") {
        is_uuid(text)
    } else {
        text.len() == 32 && is_hex(text)
    }
}

#[cfg(target_os = "linux")]
fn is_local(file: &File) -> bool {
    use nix::sys::statfs::{EXT4_SUPER_MAGIC, FsType, fstatfs};
    // nix leaves it out on musl.
    const XFS_SUPER_MAGIC: FsType = FsType(0x5846_5342);
    fstatfs(file).is_ok_and(|fs| matches!(fs.filesystem_type(), EXT4_SUPER_MAGIC | XFS_SUPER_MAGIC))
}

#[cfg(target_os = "macos")]
fn is_local(file: &File) -> bool {
    let kind = nix::sys::statfs::fstatfs(file);
    let flags = rustix::fs::fstatfs(file).map_or(0, |fs| fs.f_flags);
    kind.is_ok_and(|fs| fs.filesystem_type_name() == "apfs")
        && flags & nix::libc::MNT_LOCAL as u32 != 0
}

#[cfg(target_os = "linux")]
mod system {
    use super::Boot;
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, fstatfs, openat, openat2};
    use std::fs::File;
    use std::io::Read;

    pub(super) fn boot() -> Option<Boot> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC;
        let proc = openat(CWD, "/proc", flags | OFlags::DIRECTORY, Mode::empty()).ok()?;
        if fstatfs(&proc).ok()?.f_type != rustix::fs::PROC_SUPER_MAGIC {
            return None;
        }
        // Not if anything is mounted over it or over a folder on the way.
        let id = openat2(
            &proc,
            "sys/kernel/random/boot_id",
            flags,
            Mode::empty(),
            ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS,
        )
        .ok()?;
        Boot::new(
            &line(id.into())?,
            &line(File::open("/etc/machine-id").ok()?)?,
        )
    }

    fn line(file: File) -> Option<String> {
        let mut text = String::new();
        file.take(64).read_to_string(&mut text).ok()?;
        Some(text.strip_suffix('\n')?.to_owned())
    }
}

#[cfg(target_os = "macos")]
mod system {
    use super::Boot;
    use nix::libc;
    use std::ffi::CStr;

    pub(super) fn boot() -> Option<Boot> {
        Boot::new(&session()?, &computer()?)
    }

    /// Unlike the time of the boot, this doesn't change when the clock is set.
    fn session() -> Option<String> {
        let mut text = [0u8; 64];
        let mut length = text.len();
        // SAFETY: the kernel writes at most `length` bytes.
        let result = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                text.as_mut_ptr().cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return None;
        }
        let text = CStr::from_bytes_until_nul(&text).ok()?;
        Some(text.to_str().ok()?.to_owned())
    }

    fn computer() -> Option<String> {
        let mut id = [0u8; 16];
        let wait = libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        // SAFETY: it writes 16 bytes.
        if unsafe { libc::gethostuuid(id.as_mut_ptr(), &wait) } != 0 {
            return None;
        }
        let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
        let parts = [
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..],
        ];
        Some(parts.join("-"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "2f0c8d1e-6a51-4d0b-9c3e-0a7be4d15f62";
    const TWO: &str = "b1946ac9-2492-4d23-8c62-35e0f1a7d3c4";
    const COMPUTERS: [&str; 2] = if cfg!(target_os = "macos") {
        [
            "c7e1a5d2-3b4f-4c6d-8e9f-a0b1c2d3e4f5",
            "d8f2b6e3-4c50-4d7e-9fa0-b1c2d3e4f506",
        ]
    } else {
        [
            "c7e1a5d23b4f4c6d8e9fa0b1c2d3e4f5",
            "d8f2b6e34c504d7e9fa0b1c2d3e4f506",
        ]
    };

    fn text(id: &str, computer: &str) -> Vec<u8> {
        format!("v1 {id} {computer}").into_bytes()
    }

    #[test]
    fn only_another_boot_of_the_same_computer_ends_a_marker() {
        let now = Boot::new(TWO, COMPUTERS[0]).unwrap();
        let earlier = text(ONE, COMPUTERS[0]);
        assert!(is_over(Some(&earlier), Some(&now), true));
        assert_eq!(Boot::parse(now.text().as_bytes()), Some(now.clone()));

        // Not on a local disk, no ID for this boot, none saved.
        assert!(!is_over(Some(&earlier), Some(&now), false));
        assert!(!is_over(Some(&earlier), None, true));
        assert!(!is_over(None, Some(&now), true));
        // This boot, another computer.
        assert!(!is_over(Some(&text(TWO, COMPUTERS[0])), Some(&now), true));
        assert!(!is_over(Some(&text(ONE, COMPUTERS[1])), Some(&now), true));
    }

    #[test]
    fn a_marker_with_a_malformed_boot_counts() {
        let now = Boot::new(TWO, COMPUTERS[0]).unwrap();
        let computer = COMPUTERS[0];
        let zeros = computer.replace(|c: char| c != '-', "0");
        let zero_boot = ONE.replace(|c: char| c != '-', "0");
        for saved in [
            String::new(),
            "v1".into(),
            format!("v1 {ONE}"),
            format!("v1 {ONE} "),
            format!("v1  {computer}"),
            format!("v2 {ONE} {computer}"),
            format!("v1 {ONE} {computer}\n"),
            format!("v1 {ONE} {computer} more"),
            format!("v1 {} {computer}", &ONE[1..]),
            format!("v1 {} {computer}", ONE.replace('-', "")),
            format!("v1 {} {computer}", ONE.replace('f', "g")),
            format!("v1 {zero_boot} {computer}"),
            format!("v1 {ONE} {zeros}"),
            format!("v1 {ONE} uninitialized"),
        ] {
            assert!(
                !is_over(Some(saved.as_bytes()), Some(&now), true),
                "{saved:?}"
            );
        }
        assert!(!is_over(Some(b"v1 \xff"), Some(&now), true));
        // The same for this computer.
        for computer in ["", "uninitialized", &zeros, &computer[1..]] {
            assert_eq!(Boot::new(TWO, computer), None);
        }
        assert_eq!(Boot::new("", computer), None);
    }

    #[test]
    fn a_marker_of_this_boot_counts() {
        let marker = tempfile::NamedTempFile::new().unwrap();
        save(marker.as_file());
        assert!(!restarted_since(marker.as_file()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn other_file_systems_are_not_local() {
        for path in [
            "/proc/self/status",
            "/sys/kernel/uevent_seqnum",
            "/dev/null",
        ] {
            if let Ok(file) = File::open(path) {
                assert!(!is_local(&file), "{path}");
            }
        }
    }
}
