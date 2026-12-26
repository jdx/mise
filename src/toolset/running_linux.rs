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
    listing.incomplete = this_process_may_miss_others();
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
                    listing.incomplete |= refusal_may_hide_a_version(&proc_dir, own.as_ref());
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

/// What [`list`] sets `incomplete` to, without reading more than that needs: it stops
/// at the first process that is hidden.
pub(super) fn hides_processes() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    if this_process_may_miss_others() {
        return true;
    }
    let own = Credentials::read(Path::new("/proc/self"));
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            name.to_str()
                .is_some_and(|name| name.parse::<u32>().is_ok())
        })
        .any(|entry| {
            let proc_dir = entry.path();
            std::fs::read_link(proc_dir.join("exe"))
                .is_err_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied)
                && refusal_may_hide_a_version(&proc_dir, own.as_ref())
        })
}

fn this_process_may_miss_others() -> bool {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    may_omit_processes(&read("/proc/self/status"), &read("/proc/self/mountinfo"))
}

/// [`may_hide_a_version`], also if this process cannot read its own credentials.
fn refusal_may_hide_a_version(proc_dir: &Path, own: Option<&Credentials>) -> bool {
    own.is_none_or(|own| may_hide_a_version(proc_dir, own))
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

/// Whether the process at `proc_dir`, whose executable this one may not read, can be
/// one of the user's that runs from an installed version. Some of the user's
/// processes are never readable, such as `ssh-agent` or the user's systemd instance;
/// they must not keep versions from being pruned.
fn may_hide_a_version(proc_dir: &Path, own: &Credentials) -> bool {
    let Some(other) = Credentials::read(proc_dir) else {
        return false;
    };
    // The files of a process that hides itself (`PR_SET_DUMPABLE`) belong to root.
    let owned =
        std::fs::symlink_metadata(proc_dir.join("exe")).is_ok_and(|exe| exe.uid() == own.uids[3]);
    let same_namespace = id_maps(proc_dir) == id_maps(Path::new("/proc/self"));
    own.expects_to_read(&other, same_namespace, owned)
        // It may have ended meanwhile.
        && proc_dir.try_exists().unwrap_or(true)
}

/// The ID maps of a process, which show the user namespace it runs in: anyone may
/// read them, while the link in `/proc/<pid>/ns` needs the same access as the
/// executable. The initial namespace maps every ID, project IDs included. A kernel
/// without user namespaces has no such files.
fn id_maps(proc_dir: &Path) -> [Option<String>; 3] {
    ["uid_map", "gid_map", "projid_map"]
        .map(|name| std::fs::read_to_string(proc_dir.join(name)).ok())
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

    /// Whether a refusal by `other` says that this process is restricted or can't
    /// tell, rather than that nobody but root may read `other`. `owned` says that the
    /// files of `other` in `/proc` belong to this user.
    fn expects_to_read(&self, other: &Self, same_namespace: bool, owned: bool) -> bool {
        if same_namespace {
            owned && self.may_inspect(other)
        } else {
            // The user may read what runs in a namespace of their own, unless it hides
            // itself, so this one is hidden or root made the namespace. The
            // capabilities of `other` count only there and say nothing here.
            owned && other.uids.contains(&self.uids[3])
        }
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
    fn a_process_in_another_user_namespace_may_hide_a_version() {
        let own = Credentials::parse(STATUS).unwrap();
        // It has every capability, but only in its own namespace.
        let privileged = STATUS
            .replace("CapPrm:\t0000000000000000", "CapPrm:\t000001ffffffffff")
            .replace("CapEff:\t0000000000000000", "CapEff:\t000001ffffffffff");
        let other = Credentials::parse(&privileged).unwrap();
        assert!(own.expects_to_read(&other, false, true));
        assert!(!own.expects_to_read(&other, true, true));
        let elsewhere = privileged.replace("Uid:\t1000\t1000\t1000\t1000", "Uid:\t7\t7\t7\t7");
        let elsewhere = Credentials::parse(&elsewhere).unwrap();
        assert!(!own.expects_to_read(&elsewhere, false, true));
    }

    #[test]
    fn a_process_that_hides_itself_hides_no_version() {
        let own = Credentials::parse(STATUS).unwrap();
        for same_namespace in [true, false] {
            assert!(own.expects_to_read(&own, same_namespace, true));
            assert!(!own.expects_to_read(&own, same_namespace, false));
        }
    }

    #[test]
    fn hides_processes_agrees_with_the_listing() {
        assert_eq!(hides_processes(), list().incomplete);
    }

    #[test]
    fn this_process_may_hide_a_version() {
        let proc_dir = Path::new("/proc/self");
        assert!(may_hide_a_version(
            proc_dir,
            &Credentials::read(proc_dir).unwrap()
        ));
        let ended = Path::new("/proc/0");
        assert!(!may_hide_a_version(
            ended,
            &Credentials::read(proc_dir).unwrap()
        ));
    }
}
