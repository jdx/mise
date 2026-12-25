//! Reads running processes from `/proc`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{Listing, Process};

pub(super) fn list() -> Listing {
    let mut listing = Listing::default();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        listing.incomplete = true;
        return listing;
    };
    let own = Credentials::read(Path::new("/proc/self"));
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    listing.incomplete =
        may_omit_processes(&read("/proc/self/status"), &read("/proc/self/mountinfo"));
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let proc_dir = entry.path();
        let exe = match std::fs::read_link(proc_dir.join("exe")) {
            Ok(exe) => Some(exe),
            Err(err) => {
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    listing.uninspected += 1;
                    listing.incomplete |= own
                        .as_ref()
                        .is_none_or(|own| normally_readable(&proc_dir, own));
                }
                None
            }
        };
        let args = command_line_paths(&proc_dir);
        if exe.is_none() && args.is_empty() {
            continue;
        }
        listing.processes.push(Process {
            pid,
            name: process_name(&proc_dir),
            exe,
            args,
        });
    }
    listing
}

/// Whether `/proc` may leave out processes instead of refusing to describe them.
/// With `hidepid` it hides what this process may not inspect. That is no loss for
/// an ordinary process, but one that a sandbox restricts cannot tell what is
/// missing. Such a sandbox always sets `no_new_privs`, as `landlock(7)` requires
/// of a process without privileges.
fn may_omit_processes(own_status: &str, mountinfo: &str) -> bool {
    status_field(own_status, "NoNewPrivs").is_some_and(|value| value.trim() != "0")
        && has_hidepid(mountinfo)
}

/// Whether the topmost `/proc` in `mountinfo` is mounted with `hidepid`, which the
/// kernel writes as a number or a name.
fn has_hidepid(mountinfo: &str) -> bool {
    let proc_mount = mountinfo
        .lines()
        .rfind(|line| line.split(' ').nth(4) == Some("/proc"));
    let options = proc_mount.and_then(|line| line.split_once(" - ")?.1.split(' ').nth(2));
    options
        .unwrap_or_default()
        .split(',')
        .filter_map(|option| option.strip_prefix("hidepid="))
        .any(|value| !matches!(value, "0" | "off"))
}

fn status_field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
}

/// Whether the kernel lets this process read the executable of the one at
/// `proc_dir` when nothing else, such as the sandbox of `mise exec`, forbids it.
/// Some of the user's processes are never readable, such as `ssh-agent` or the
/// user's systemd instance; they must not keep versions from being pruned.
fn normally_readable(proc_dir: &Path, own: &Credentials) -> bool {
    // The files of a process that hides itself (`PR_SET_DUMPABLE`) belong to root.
    std::fs::symlink_metadata(proc_dir.join("exe")).is_ok_and(|exe| exe.uid() == own.uids[3])
        && Credentials::read(proc_dir).is_some_and(|other| own.may_inspect(&other))
}

/// What `ptrace(2)` compares under "Ptrace access mode checking".
#[derive(Debug, PartialEq, Eq)]
struct Credentials {
    /// The real, effective, saved and filesystem user IDs.
    uids: [u32; 4],
    gids: [u32; 4],
    permitted: u64,
    effective: u64,
}

impl Credentials {
    fn read(proc_dir: &Path) -> Option<Self> {
        Self::parse(&std::fs::read_to_string(proc_dir.join("status")).ok()?)
    }

    fn parse(status: &str) -> Option<Self> {
        let field = |name| status_field(status, name);
        let ids = |name| {
            let ids = field(name)?.split_whitespace().map(|id| id.parse().ok());
            ids.collect::<Option<Vec<_>>>()?.try_into().ok()
        };
        let capabilities = |name| u64::from_str_radix(field(name)?.trim(), 16).ok();
        Some(Self {
            uids: ids("Uid")?,
            gids: ids("Gid")?,
            permitted: capabilities("CapPrm")?,
            effective: capabilities("CapEff")?,
        })
    }

    /// Whether `other` runs as the same user and group and has no capability that
    /// this process lacks.
    fn may_inspect(&self, other: &Self) -> bool {
        other.uids[..3].iter().all(|uid| *uid == self.uids[3])
            && other.gids[..3].iter().all(|gid| *gid == self.gids[3])
            && other.permitted & !self.effective == 0
    }
}

/// The absolute paths in a process's command line.
fn command_line_paths(proc_dir: &Path) -> Vec<PathBuf> {
    let Ok(cmdline) = std::fs::read(proc_dir.join("cmdline")) else {
        return vec![];
    };
    cmdline
        .split(|b| *b == 0)
        .filter(|arg| arg.first() == Some(&b'/'))
        .map(|arg| PathBuf::from(OsStr::from_bytes(arg)))
        .collect()
}

fn process_name(proc_dir: &Path) -> String {
    std::fs::read_to_string(proc_dir.join("comm"))
        .map(|comm| comm.trim_end().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Converts a process's start time, which `/proc` counts in clock ticks since
/// boot, to the wall-clock time links record their changes in.
pub(super) fn start_time(pid: u32) -> Option<SystemTime> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let boot: u64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    let ticks_per_second = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|ticks| u64::try_from(ticks).ok())
        .filter(|ticks| *ticks > 0)?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name in field 2 may contain spaces and parentheses, so count
    // from the last `)`. The start time is field 22.
    let ticks: u64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    Some(
        UNIX_EPOCH
            + Duration::from_secs(boot)
            + Duration::from_millis(ticks * 1000 / ticks_per_second),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "Name:\tmise\nUid:\t1000\t1000\t1000\t1000\n\
        Gid:\t1000\t1000\t1000\t1000\nCapInh:\t0000000000000000\n\
        CapPrm:\t0000000000000000\nCapEff:\t0000000000000000\n";

    #[test]
    fn only_ordinary_processes_of_the_user_are_expected_to_be_readable() {
        let own = Credentials::parse(STATUS).unwrap();
        let may_inspect = |status: &str| own.may_inspect(&Credentials::parse(status).unwrap());
        assert!(may_inspect(STATUS));
        assert!(!may_inspect(&STATUS.replace("Uid:\t1000", "Uid:\t0")));
        assert!(!may_inspect(&STATUS.replace("Gid:\t1000", "Gid:\t27")));
        // systemd's user instance keeps CAP_WAKE_ALARM.
        assert!(!may_inspect(
            &STATUS.replace("CapPrm:\t0000000", "CapPrm:\t0000008")
        ));
        assert_eq!(Credentials::parse("Name:\tmise\n"), None);
    }

    #[test]
    fn a_restricted_process_may_miss_others_with_hidepid() {
        let mount = |options: &str| {
            format!("52 47 0:24 / /proc rw,nosuid,relatime shared:12 - proc proc {options}\n")
        };
        for (options, expected) in [
            ("rw", false),
            ("rw,gid=27", false),
            ("rw,hidepid=0", false),
            ("rw,hidepid=off", false),
            ("rw,hidepid=1", true),
            ("rw,gid=27,hidepid=2", true),
            ("rw,hidepid=noaccess", true),
            ("rw,hidepid=invisible", true),
            ("rw,hidepid=ptraceable", true),
        ] {
            assert_eq!(has_hidepid(&mount(options)), expected, "{options}");
        }
        let hidden = mount("rw,hidepid=invisible");
        assert!(!has_hidepid(&format!("{hidden}{}", mount("rw"))));
        assert!(has_hidepid(&format!("{}{hidden}", mount("rw"))));
        let elsewhere = hidden.replace(" /proc ", " /srv/proc ");
        assert!(!has_hidepid(&elsewhere));
        assert!(!has_hidepid(""));

        // Without `no_new_privs` no sandbox of mise restricts this process.
        for (status, expected) in [("NoNewPrivs:\t1\n", true), ("NoNewPrivs:\t0\n", false)] {
            assert_eq!(may_omit_processes(status, &hidden), expected);
            assert!(!may_omit_processes(status, &mount("rw")));
        }
    }

    #[test]
    fn this_process_is_readable() {
        let proc_dir = Path::new("/proc/self");
        assert!(normally_readable(
            proc_dir,
            &Credentials::read(proc_dir).unwrap()
        ));
    }
}
