//! Finds processes that are running from a tool's install directory.
//!
//! Pruning decides which versions are unused from tracked configs and tool
//! stubs. A process started before an upgrade, or before `mise use` moved a
//! config to a newer version, can still be running from a version that none of
//! them name any more. Removing that version deletes files the process may
//! still load, so a version a live process runs from is in use.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fmt::{Display, Formatter};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::toolset::ToolVersion;

/// A process running from an install directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProcess {
    pub pid: u32,
    pub name: String,
}

impl Display for RunningProcess {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid {} ({})", self.pid, self.name)
    }
}

/// What [`processes_running_from`] found.
#[derive(Debug, Default)]
pub(crate) struct Running {
    /// The processes running from each version, keyed by install path.
    /// Versions no process was found for are absent.
    pub(crate) processes: BTreeMap<PathBuf, Vec<RunningProcess>>,
    /// Some of the user's processes could not be seen, for example from inside a
    /// sandbox, so a version absent from `processes` may still be in use.
    pub(crate) incomplete: bool,
}

/// Whether [`Running::incomplete`] would be set. Takes less time than looking for the
/// processes of a version.
pub(crate) fn hides_processes() -> bool {
    sys::hides_processes()
}

/// Returns the processes running from each of `tvs`.
///
/// A process runs from an install when its executable, or an absolute path in
/// its command line, is inside that directory. The command line covers
/// interpreted tools: their executable is the interpreter, often from another
/// install, while the script they run lives in the tool's own directory.
///
/// A command-line path can go through one of the tool's runtime links, such as
/// `installs/node/latest`, which an upgrade retargets while the process keeps
/// running. A link that has not changed since the process started is followed.
/// A path that names the process's own executable, such as the program path a
/// launcher found on PATH, gets its version from where the executable is.
/// Otherwise the version the process started from is unknown, so every one of
/// `tvs` for that tool counts as running until the process exits.
///
/// Processes are read from `/proc` on Linux, `libproc` and `sysctl` on macOS,
/// and the process APIs on Windows. Processes that cannot be inspected, such as
/// another user's, are skipped. [`Running::incomplete`] says when even the user's
/// own ordinary processes could not be inspected.
pub(crate) fn processes_running_from(tvs: &[&ToolVersion]) -> Running {
    if tvs.is_empty() {
        return Running::default();
    }
    let candidates = tvs
        .iter()
        .map(|tv| {
            let path = tv.install_path();
            let links_dirs = links_dirs_of(&path, tv.ba().installs_path());
            Candidate {
                path,
                links_dirs,
                links_may_be_gone: false,
                shared_links_root: None,
            }
        })
        .collect::<Vec<_>>();
    scan(&candidates)
}

/// [`processes_running_from`] for directories that are no installed version any more:
/// each with the directories holding the runtime links that may point, or have pointed,
/// at it.
pub(crate) fn processes_running_in(dirs: Vec<(PathBuf, Vec<PathBuf>)>) -> Running {
    if dirs.is_empty() {
        return Running::default();
    }
    let candidates = dirs
        .into_iter()
        .map(|(path, links_dirs)| Candidate {
            shared_links_root: crate::install_layout::resolver::is_primary_install(&path)
                .then(|| crate::dirs::INSTALLS.to_path_buf()),
            path,
            links_dirs,
            links_may_be_gone: true,
        })
        .collect::<Vec<_>>();
    scan(&candidates)
}

/// The directories holding the runtime links that may point at `install_path`.
/// A `<tool>/<version>` installation keeps them beside it, which for a system
/// or shared copy of a version is not the backend's own `installs_path`. The
/// user's own links are checked too: `mise installs select` can point them at a
/// system or shared installation.
fn links_dirs_of(install_path: &Path, backend_links_dir: &Path) -> Vec<PathBuf> {
    let identity = crate::install_layout::resolver::dir_name_of(install_path).is_some();
    let own = links_dir_in(install_path, backend_links_dir, identity, |store| {
        crate::install_layout::resolver::is_primary_store(store)
    });
    let mut dirs = vec![own];
    if dirs[0] != backend_links_dir {
        dirs.push(backend_links_dir.to_path_buf());
    }
    dirs
}

/// An identity-layout installation sits in an install store. The user's own
/// store is apart from the installs directory, whose tool directory
/// (`backend_links_dir`) holds the links; a shared or system root is its own
/// store, so the links are in that root's directory for the tool.
fn links_dir_in(
    install_path: &Path,
    backend_links_dir: &Path,
    identity: bool,
    is_primary_store: impl Fn(&Path) -> bool,
) -> PathBuf {
    match (install_path.parent(), backend_links_dir.file_name()) {
        (Some(parent), _) if !identity => parent.to_path_buf(),
        (Some(store), Some(tool)) if !is_primary_store(store) => store.join(tool),
        _ => backend_links_dir.to_path_buf(),
    }
}

#[cfg(target_os = "linux")]
#[path = "running_linux.rs"]
mod sys;
#[cfg(target_os = "macos")]
#[path = "running_macos.rs"]
mod sys;
#[cfg(windows)]
#[path = "running_windows.rs"]
mod sys;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod sys {
    use super::Listing;

    pub(super) fn list() -> Listing {
        Listing::default()
    }

    pub(super) fn hides_processes() -> bool {
        false
    }

    pub(super) fn start_time(_pid: u32) -> Option<std::time::SystemTime> {
        None
    }
}

/// Process start times are only known to the second on some platforms.
const START_TIME_SLACK: Duration = Duration::from_secs(2);

/// Bounds following a chain of runtime links, such as `latest` -> `20` -> `20.1.0`.
const MAX_LINKS: usize = 8;

/// An install directory that pruning may remove.
pub(super) struct Candidate {
    /// The version's install directory.
    pub(super) path: PathBuf,
    /// The directories holding the tool's runtime links, such as `latest` or
    /// `20`, which may point at `path`.
    pub(super) links_dirs: Vec<PathBuf>,
    /// Whether the links to `path` may have been removed while a process started through
    /// one still runs, as they are for a partial installation. A path through a link that
    /// is gone then counts as one into `path`.
    pub(super) links_may_be_gone: bool,
    /// The directory of the tool directories, when any of them can have linked to `path`:
    /// every spelling of a tool links the same identity-layout installation, and the
    /// directory of a spelling goes away with its last link. A path through a link that is
    /// gone from any of them then counts as one into `path`, if what it names is there.
    pub(super) shared_links_root: Option<PathBuf>,
}

/// What the platform could read about one process.
pub(super) struct Process {
    pub(super) pid: u32,
    pub(super) name: String,
    pub(super) exe: Option<PathBuf>,
    /// The absolute paths in the command line.
    pub(super) args: Vec<PathBuf>,
}

#[derive(Default)]
pub(super) struct Listing {
    pub(super) processes: Vec<Process>,
    /// Processes whose executable could not be read for lack of permission.
    pub(super) uninspected: usize,
    /// The listing lacks processes that this user can normally inspect. Never set
    /// on Windows.
    pub(super) incomplete: bool,
}

struct Install<'a> {
    candidate: &'a Candidate,
    // The executable path is reported with symlinks resolved, so match the
    // resolved paths as well as the ones mise uses.
    roots: Vec<PathBuf>,
    links_dirs: Vec<PathBuf>,
    shared_links_roots: Vec<PathBuf>,
}

impl Install<'_> {
    fn contains(&self, path: &Path) -> bool {
        let path = comparable(path);
        self.roots.iter().any(|root| path.starts_with(root))
    }
}

/// The file at a path inside each version of a tool, resolved, read once per
/// scan and shared by every candidate of that tool.
#[derive(Default)]
struct VersionFiles(RefCell<HashMap<(PathBuf, PathBuf), Vec<PathBuf>>>);

impl VersionFiles {
    /// Whether `exe` is the file at `rest` inside one of the versions in
    /// `links_dir`. A process started through `<link>/<rest>` then runs the
    /// version the link named when it started, whatever the link names now.
    /// The file is resolved within each version, so `bin/tool` may be a link
    /// to `../libexec/tool`, but it must stay inside that version.
    fn contains(&self, links_dir: &Path, rest: &Path, exe: &Path) -> bool {
        if rest.as_os_str().is_empty() {
            return false;
        }
        let exe = comparable(exe);
        self.0
            .borrow_mut()
            .entry((links_dir.to_path_buf(), rest.to_path_buf()))
            .or_insert_with(|| {
                std::fs::read_dir(links_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|entry| {
                        let root = comparable(&entry.path().canonicalize().ok()?);
                        let file = comparable(&entry.path().join(rest).canonicalize().ok()?);
                        file.starts_with(&root).then_some(file)
                    })
                    .collect()
            })
            .contains(&exe)
    }
}

/// Windows paths ignore case and may carry a `\\?\` prefix.
fn comparable(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(dunce::simplified(path).to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

pub(super) fn scan(candidates: &[Candidate]) -> Running {
    let installs = candidates
        .iter()
        .map(|candidate| Install {
            candidate,
            roots: with_resolved(&candidate.path),
            links_dirs: candidate
                .links_dirs
                .iter()
                .flat_map(|dir| with_resolved(dir))
                .collect(),
            shared_links_roots: candidate
                .shared_links_root
                .iter()
                .flat_map(|dir| with_resolved(dir))
                .collect(),
        })
        .collect::<Vec<_>>();
    let version_files = VersionFiles::default();
    let mut found: BTreeMap<PathBuf, Vec<RunningProcess>> = BTreeMap::new();
    let listing = sys::list();
    for process in &listing.processes {
        let started = OnceCell::new();
        let started = || *started.get_or_init(|| sys::start_time(process.pid));
        for install in &installs {
            if runs_from(
                install,
                &version_files,
                process.exe.as_deref(),
                &process.args,
                &started,
            ) {
                found
                    .entry(install.candidate.path.clone())
                    .or_default()
                    .push(RunningProcess {
                        pid: process.pid,
                        name: process.name.clone(),
                    });
            }
        }
    }
    if listing.uninspected > 0 {
        debug!(
            "could not read the executable of {} processes; pruning cannot tell whether they run from a tool version",
            listing.uninspected
        );
    }
    for processes in found.values_mut() {
        processes.sort_by_key(|p| p.pid);
    }
    Running {
        processes: found,
        incomplete: listing.incomplete,
    }
}

fn runs_from(
    install: &Install,
    version_files: &VersionFiles,
    exe: Option<&Path>,
    args: &[PathBuf],
    started: &dyn Fn() -> Option<SystemTime>,
) -> bool {
    if exe.is_some_and(|exe| install.contains(exe)) || args.iter().any(|a| install.contains(a)) {
        return true;
    }
    let through_a_gone_link = args.iter().any(|arg| {
        install.shared_links_roots.iter().any(|root| {
            let Some((tool_dir, _)) = split_at_child(arg, root) else {
                return false;
            };
            let Some((entry, rest)) = split_at_child(arg, &tool_dir) else {
                return false;
            };
            matches!(follow_link(&entry), Followed::Missing)
                && install.candidate.path.join(&rest).exists()
                && !is_installation_in(root, &tool_dir)
                && !exe.is_some_and(|exe| version_files.contains(&tool_dir, &rest, exe))
        })
    });
    if through_a_gone_link {
        return true;
    }
    args.iter().any(|arg| {
        install.links_dirs.iter().any(|links_dir| {
            let Some((entry, rest)) = split_at_child(arg, links_dir) else {
                return false;
            };
            match follow_link(&entry) {
                // A real version directory, which the check above covered.
                Followed::NotALink => false,
                Followed::Missing if !install.candidate.links_may_be_gone => false,
                Followed::Link { target, changed }
                    if started().is_some_and(|start| changed + START_TIME_SLACK < start) =>
                {
                    install.contains(&target.join(rest))
                }
                // The link changed after the process started through it, or
                // cannot be followed, so it may have named this version then.
                // Unless the path is the process's own executable: that
                // lies in the version the link named, which is not this one.
                Followed::Link { .. } | Followed::Broken | Followed::Missing => {
                    !exe.is_some_and(|exe| version_files.contains(links_dir, &rest, exe))
                }
            }
        })
    })
}

/// Whether `dir` is an installation in the installs directory `root` and so no directory of
/// a tool's links. The two are side by side unless the install store was moved.
fn is_installation_in(root: &Path, dir: &Path) -> bool {
    dir.file_name().is_some_and(|name| {
        crate::install_layout::catalog::Catalog::new(root).is_reserved(&name.to_string_lossy())
    })
}

fn with_resolved(path: &Path) -> Vec<PathBuf> {
    let mut paths = vec![comparable(path)];
    if let Ok(resolved) = path.canonicalize() {
        let resolved = comparable(&resolved);
        if resolved != paths[0] {
            paths.push(resolved);
        }
    }
    paths
}

/// Splits `path` into the child of `dir` it goes through and the rest.
fn split_at_child(path: &Path, dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let (path, dir) = (comparable(path), comparable(dir));
    let mut components = path.strip_prefix(&dir).ok()?.components();
    let Some(Component::Normal(child)) = components.next() else {
        return None;
    };
    Some((dir.join(child), components.as_path().to_path_buf()))
}

enum Followed {
    NotALink,
    /// Nothing is there, which may have been a link before.
    Missing,
    /// The directory the link names now, and when the most recently
    /// changed link along the way was written.
    Link {
        target: PathBuf,
        changed: SystemTime,
    },
    Broken,
}

fn follow_link(path: &Path) -> Followed {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Followed::Missing,
        _ => return Followed::NotALink,
    }
    let mut current = path.to_path_buf();
    let mut changed = UNIX_EPOCH;
    for _ in 0..MAX_LINKS {
        let Ok(meta) = std::fs::symlink_metadata(&current) else {
            return Followed::Broken;
        };
        if !meta.file_type().is_symlink() {
            return match current.canonicalize() {
                Ok(target) => Followed::Link {
                    target: comparable(&target),
                    changed,
                },
                Err(_) => Followed::Broken,
            };
        }
        let (Ok(modified), Ok(target), Some(parent)) = (
            meta.modified(),
            std::fs::read_link(&current),
            current.parent(),
        ) else {
            return Followed::Broken;
        };
        changed = changed.max(modified);
        current = parent.join(target);
    }
    Followed::Broken
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::io::BufRead;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, SystemTime};

    use super::*;

    /// Kills the child when a test ends, including when an assertion fails.
    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn(cmd: &mut Command) -> Running {
        // Copying an executable and starting it right away can fail with
        // ETXTBSY while another test thread forks with the copy still open.
        for _ in 0..50 {
            match cmd.spawn() {
                Ok(child) => return Running(child),
                Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("failed to spawn {cmd:?}: {err}"),
            }
        }
        panic!("{cmd:?} stayed busy");
    }

    /// Puts a `sleep` program at `dest`. The file keeps the name `sleep`
    /// because multi-call coreutils and busybox pick the program to run from it.
    #[cfg(target_os = "linux")]
    fn put_sleep(dest: &Path) {
        let system = ["/usr/bin/sleep", "/bin/sleep"]
            .into_iter()
            .map(Path::new)
            .find(|p| p.exists())
            .expect("sleep binary");
        std::fs::copy(system, dest).unwrap();
    }

    /// Compiles a `sleep` program to `dest`.
    ///
    /// A copy of `/bin/sleep` will not do on macOS. It is a platform binary
    /// with launch constraints, so the copy is killed when it starts, and
    /// syspolicyd then examines the copy in the background. Once the test has
    /// removed its temporary directory, that examination crashes syspolicyd,
    /// and while launchd holds off restarting it, every newly written
    /// executable on the machine waits. The CI Macs ended up with syspolicyd
    /// in a crash loop and new scripts stalling for 30 seconds or more. A
    /// program compiled here is an ordinary ad-hoc signed binary, which runs.
    #[cfg(target_os = "macos")]
    fn put_sleep(dest: &Path) {
        use std::io::Write;
        const SOURCE: &str = "#include <stdlib.h>\n#include <unistd.h>\n\
            int main(int argc, char **argv) { sleep(argc > 1 ? atoi(argv[1]) : 30); return 0; }\n";
        let mut cc = Command::new("cc")
            .args(["-x", "c", "-o"])
            .arg(dest)
            .arg("-")
            .stdin(Stdio::piped())
            .spawn()
            .expect("cc, from the Xcode Command Line Tools");
        cc.stdin
            .take()
            .unwrap()
            .write_all(SOURCE.as_bytes())
            .unwrap();
        assert!(cc.wait().unwrap().success(), "cc failed to build sleep");
    }

    /// A temporary directory for a test that runs a compiled program from it.
    ///
    /// On macOS it is left in place when the test ends. The first run of a
    /// new executable makes syspolicyd examine the file in the background,
    /// and an examination that finds the file gone crashes syspolicyd. While
    /// launchd holds off restarting it, every newly written executable on the
    /// machine waits, and on the CI Macs the crashes repeated until new
    /// scripts stalled for 30 seconds or more. The directories stay in the
    /// temporary directory, where the system (or the CI host) removes them
    /// later.
    fn binary_tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .disable_cleanup(cfg!(target_os = "macos"))
            .tempdir()
            .unwrap()
    }

    /// Puts sleep into `install`'s `bin` directory.
    fn install_with_sleep(install: &Path) -> PathBuf {
        let bin = install.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sleep = bin.join("sleep");
        put_sleep(&sleep);
        sleep
    }

    /// Writes a script into `install` that runs until its stdin closes,
    /// without starting a child that would outlive the test.
    fn install_with_script(install: &Path) {
        std::fs::create_dir_all(install.join("bin")).unwrap();
        std::fs::write(install.join("bin/tool.sh"), "read -r line\n").unwrap();
    }

    /// Runs `script` through `sh`, so the executable is outside the install
    /// and only the command line names the script.
    fn run_script(script: &Path) -> Running {
        spawn(Command::new("sh").arg(script).stdin(Stdio::piped()))
    }

    fn candidate(path: &Path) -> Candidate {
        Candidate {
            path: path.to_path_buf(),
            links_dirs: vec![path.parent().unwrap().to_path_buf()],
            links_may_be_gone: false,
            shared_links_root: None,
        }
    }

    #[test]
    fn links_dir_of_a_system_copy_is_beside_it() {
        let user = Path::new("/home/u/.local/share/mise/installs/tiny");
        let system = Path::new("/usr/local/share/mise/installs/tiny/1.0.0");
        assert_eq!(
            links_dirs_of(system, user),
            [Path::new("/usr/local/share/mise/installs/tiny"), user]
        );
        assert_eq!(links_dirs_of(&user.join("1.0.0"), user), [user]);
    }

    #[test]
    fn links_dir_of_an_identity_install_is_its_roots_tool_dir() {
        let user = Path::new("/home/u/.local/share/mise/installs/tiny");
        let primary = Path::new("/home/u/.local/share/mise/store");
        let is_primary = |store: &Path| store == primary;
        assert_eq!(
            links_dir_in(&primary.join("tiny-1.0.0-abc"), user, true, is_primary),
            user
        );
        assert_eq!(
            links_dir_in(
                Path::new("/usr/local/share/mise/installs/tiny-1.0.0-abc"),
                user,
                true,
                is_primary
            ),
            Path::new("/usr/local/share/mise/installs/tiny")
        );
    }

    fn scan_processes(candidates: &[Candidate]) -> BTreeMap<PathBuf, Vec<RunningProcess>> {
        scan(candidates).processes
    }

    fn pids(found: &BTreeMap<PathBuf, Vec<RunningProcess>>, install: &Path) -> Vec<u32> {
        found
            .get(install)
            .map(|processes| processes.iter().map(|p| p.pid).collect())
            .unwrap_or_default()
    }

    fn link_written_at(link: &Path, at: SystemTime) {
        crate::file::set_symlink_times(link, Some(at), Some(at)).unwrap();
    }

    #[test]
    fn the_list_is_complete_outside_a_sandbox() {
        // Also with processes around that nobody else may inspect.
        assert!(!sys::list().incomplete);
    }

    /// Run by the next test in a sandbox: prints what the list says.
    #[cfg(target_os = "macos")]
    #[test]
    fn sandboxed_list_helper() {
        if std::env::var_os("MISE_TEST_SANDBOXED_LIST").is_some() {
            // The parent is the test that starts this one.
            let parent = sys::command_line_paths(std::os::unix::process::parent_id() as i32);
            println!(
                "incomplete={} parent={:?}",
                sys::list().incomplete,
                parent.err().map(|err| err.kind())
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn refused_processes_make_the_list_incomplete() {
        let list = |rules: &str| {
            let output = Command::new("/usr/bin/sandbox-exec")
                .args(["-p", &format!("(version 1)(allow default){rules}")])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("toolset::running::tests::sandboxed_list_helper")
                .env("MISE_TEST_SANDBOXED_LIST", "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(output.status.success(), "{rules}: {stdout}");
            let result = stdout.lines().find(|line| line.contains("incomplete="));
            let result = result.unwrap_or_else(|| panic!("{rules}: {stdout}"));
            result[result.find("incomplete=").unwrap()..].to_string()
        };
        let process_info =
            "(deny process-info*)(allow process-info* (target self))(allow process-info-listpids)";
        // macOS refuses the command lines only together with process-info.
        let command_lines = r#"(deny sysctl-read (sysctl-name-prefix "kern.procargs"))"#;
        assert_eq!(list(""), "incomplete=false parent=None");
        assert_eq!(list(process_info), "incomplete=true parent=None");
        assert_eq!(
            list(&format!("{process_info}{command_lines}")),
            "incomplete=true parent=Some(PermissionDenied)"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn lists_every_process_on_macos() {
        let listed = sys::list().processes.len();
        let ps = Command::new("ps")
            .args(["-A", "-o", "pid="])
            .output()
            .unwrap();
        let total = String::from_utf8_lossy(&ps.stdout).lines().count();
        // Some processes cannot be inspected, but a prefix of the list would
        // fall far short of this.
        assert!(listed * 2 > total, "listed {listed} of {total} processes");
    }

    #[test]
    fn finds_a_process_by_its_executable() {
        let tmp = binary_tempdir();
        let install = tmp.path().join("installs/tool/1.0.0");
        let idle = tmp.path().join("installs/tool/2.0.0");
        std::fs::create_dir_all(&idle).unwrap();
        let sleep = install_with_sleep(&install);
        let mut child = spawn(Command::new(&sleep).arg("30"));

        let found = scan_processes(&[candidate(&install), candidate(&idle)]);
        assert_eq!(pids(&found, &install), vec![child.0.id()]);
        assert_eq!(found[&install][0].name, "sleep");
        assert!(!found.contains_key(&idle));

        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert!(!scan_processes(&[candidate(&install)]).contains_key(&install));
    }

    #[test]
    fn finds_an_interpreted_tool_by_its_command_line() {
        let tmp = tempfile::tempdir().unwrap();
        let install = tmp.path().join("installs/tool/1.0.0");
        install_with_script(&install);
        let child = run_script(&install.join("bin/tool.sh"));

        let found = scan_processes(&[candidate(&install)]);
        assert_eq!(pids(&found, &install), vec![child.0.id()]);
    }

    #[test]
    fn matches_whole_path_components() {
        let tmp = binary_tempdir();
        let running = tmp.path().join("installs/tool/1.0.10");
        let sibling = tmp.path().join("installs/tool/1.0.1");
        std::fs::create_dir_all(&sibling).unwrap();
        let sleep = install_with_sleep(&running);
        let _child = spawn(Command::new(&sleep).arg("30"));

        let found = scan_processes(&[candidate(&sibling)]);
        assert!(!found.contains_key(&sibling));
    }

    #[test]
    fn finds_a_process_through_a_symlinked_install_path() {
        let tmp = binary_tempdir();
        let real = tmp.path().join("real/1.0.0");
        let sleep = install_with_sleep(&real);
        let linked = tmp.path().join("linked");
        std::os::unix::fs::symlink(tmp.path().join("real"), &linked).unwrap();
        let install = linked.join("1.0.0");
        let child = spawn(Command::new(&sleep).arg("30"));

        let found = scan_processes(&[candidate(&install)]);
        assert_eq!(pids(&found, &install), vec![child.0.id()]);
    }

    #[test]
    fn follows_a_runtime_link_that_has_not_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = tmp.path().join("installs/tool");
        let used = tool.join("1.0.0");
        let other = tool.join("2.0.0");
        install_with_script(&used);
        install_with_script(&other);
        let link = tool.join("1");
        std::os::unix::fs::symlink("./1.0.0", &link).unwrap();
        link_written_at(&link, SystemTime::now() - Duration::from_secs(3600));
        let child = run_script(&link.join("bin/tool.sh"));

        let found = scan_processes(&[candidate(&used), candidate(&other)]);
        assert_eq!(pids(&found, &used), vec![child.0.id()]);
        assert!(!found.contains_key(&other));
    }

    #[test]
    fn keeps_every_version_a_retargeted_link_may_have_named() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = tmp.path().join("installs/tool");
        let old = tool.join("1.0.0");
        let new = tool.join("2.0.0");
        install_with_script(&old);
        install_with_script(&new);
        let latest = tool.join("latest");
        std::os::unix::fs::symlink("./1.0.0", &latest).unwrap();
        link_written_at(&latest, SystemTime::now() - Duration::from_secs(3600));
        let child = run_script(&latest.join("bin/tool.sh"));

        // An upgrade retargets the link while the process keeps running from
        // the version it started with.
        std::fs::remove_file(&latest).unwrap();
        std::os::unix::fs::symlink("./2.0.0", &latest).unwrap();

        let found = scan_processes(&[candidate(&old)]);
        assert_eq!(pids(&found, &old), vec![child.0.id()]);
    }

    #[test]
    fn keeps_what_a_removed_tool_directory_may_have_linked() {
        let tmp = tempfile::tempdir().unwrap();
        let installs = tmp.path().join("installs");
        let install = installs.join("tool-abcdefgh");
        install_with_script(&install);
        let spelling = installs.join("aqua-owner-tool");
        std::fs::create_dir_all(&spelling).unwrap();
        std::os::unix::fs::symlink("../tool-abcdefgh", spelling.join("1.0.0")).unwrap();
        std::fs::write(install.join("bin/tool.sh"), "echo started\nread -r line\n").unwrap();
        // A directory that is gone from another installation was never a link to this one.
        let elsewhere = crate::install_layout::catalog::Catalog::new(&installs)
            .allocate(&crate::install_layout::identity::InstallIdentity {
                backend: "aqua:test/elsewhere".into(),
                version: "1.0.0".into(),
                platform: "linux-x64".into(),
                ..Default::default()
            })
            .unwrap();
        let mut child = spawn(
            Command::new("sh")
                .arg(spelling.join("1.0.0/bin/tool.sh"))
                .arg(installs.join(&elsewhere.dir).join("lib"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped()),
        );
        // The shell must have opened the script before the link to it goes away.
        let mut started = String::new();
        std::io::BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut started)
            .unwrap();
        assert_eq!(started, "started\n");
        std::fs::remove_dir_all(&spelling).unwrap();

        let known_links_only = Candidate {
            links_dirs: vec![installs.join("tool")],
            links_may_be_gone: true,
            ..candidate(&install)
        };
        assert_eq!(
            pids(&scan_processes(&[known_links_only]), &install),
            Vec::<u32>::new()
        );
        // The script is not in this one, so the process cannot have been started from it.
        let unrelated = installs.join("other-abcdefgh");
        std::fs::create_dir_all(unrelated.join("bin")).unwrap();
        let any_spelling = |path: &Path| Candidate {
            links_dirs: vec![installs.join("tool")],
            links_may_be_gone: true,
            shared_links_root: Some(installs.clone()),
            ..candidate(path)
        };
        let found = scan_processes(&[any_spelling(&install), any_spelling(&unrelated)]);
        assert_eq!(pids(&found, &install), vec![child.0.id()]);
        assert_eq!(pids(&found, &unrelated), Vec::<u32>::new());
    }

    #[test]
    fn an_executable_started_through_a_retargeted_link_keeps_only_its_version() {
        let tmp = binary_tempdir();
        let tool = tmp.path().join("installs/tool");
        let old = tool.join("1.0.0");
        let new = tool.join("2.0.0");
        let older = tool.join("0.9.0");
        install_with_sleep(&old);
        install_with_sleep(&new);
        install_with_sleep(&older);
        let latest = tool.join("latest");
        std::os::unix::fs::symlink("./1.0.0", &latest).unwrap();
        link_written_at(&latest, SystemTime::now() - Duration::from_secs(3600));
        // A launcher that finds the tool on PATH runs it by a path through the
        // link, which becomes the command line's first argument.
        let child = spawn(Command::new(latest.join("bin/sleep")).arg("30"));

        std::fs::remove_file(&latest).unwrap();
        std::os::unix::fs::symlink("./2.0.0", &latest).unwrap();

        let found = scan_processes(&[candidate(&old), candidate(&new), candidate(&older)]);
        assert_eq!(pids(&found, &old), vec![child.0.id()]);
        assert!(!found.contains_key(&new));
        assert!(!found.contains_key(&older));
    }

    #[test]
    fn an_executable_linked_inside_its_version_keeps_only_its_version() {
        let tmp = binary_tempdir();
        let tool = tmp.path().join("installs/tool");
        let (old, new) = (tool.join("1.0.0"), tool.join("2.0.0"));
        // `bin/sleep` is a link to `../libexec/sleep`, so the executable the
        // platform reports does not end in the path the process started by.
        for version in [&old, &new] {
            let libexec = version.join("libexec");
            std::fs::create_dir_all(&libexec).unwrap();
            put_sleep(&libexec.join("sleep"));
            std::fs::create_dir_all(version.join("bin")).unwrap();
            std::os::unix::fs::symlink("../libexec/sleep", version.join("bin/sleep")).unwrap();
        }
        let latest = tool.join("latest");
        std::os::unix::fs::symlink("./1.0.0", &latest).unwrap();
        link_written_at(&latest, SystemTime::now() - Duration::from_secs(3600));
        let child = spawn(Command::new(latest.join("bin/sleep")).arg("30"));

        std::fs::remove_file(&latest).unwrap();
        std::os::unix::fs::symlink("./2.0.0", &latest).unwrap();

        let found = scan_processes(&[candidate(&old), candidate(&new)]);
        assert_eq!(pids(&found, &old), vec![child.0.id()]);
        assert!(!found.contains_key(&new));
    }

    #[test]
    fn an_identity_layout_executable_keeps_only_its_version() {
        let tmp = binary_tempdir();
        let installs = tmp.path().join("installs");
        let tool = installs.join("tool");
        std::fs::create_dir_all(&tool).unwrap();
        // Each version is a link to the directory named by its identity.
        for (version, dir) in [("1.0.0", "tool-aaaa"), ("2.0.0", "tool-bbbb")] {
            install_with_sleep(&installs.join(dir));
            std::os::unix::fs::symlink(format!("../{dir}"), tool.join(version)).unwrap();
        }
        let latest = tool.join("latest");
        std::os::unix::fs::symlink("./1.0.0", &latest).unwrap();
        link_written_at(&latest, SystemTime::now() - Duration::from_secs(3600));
        let child = spawn(Command::new(latest.join("bin/sleep")).arg("30"));

        std::fs::remove_file(&latest).unwrap();
        std::os::unix::fs::symlink("./2.0.0", &latest).unwrap();

        let (old, new) = (tool.join("1.0.0"), tool.join("2.0.0"));
        let found = scan_processes(&[candidate(&old), candidate(&new)]);
        assert_eq!(pids(&found, &old), vec![child.0.id()]);
        assert!(!found.contains_key(&new));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::path::Path;
    use std::process::{Child, Command, Stdio};

    use super::*;

    /// Kills the child when a test ends, including when an assertion fails.
    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn candidate(path: &Path) -> Candidate {
        Candidate {
            path: path.to_path_buf(),
            links_dirs: vec![path.parent().unwrap().to_path_buf()],
            links_may_be_gone: false,
            shared_links_root: None,
        }
    }

    fn scan_processes(candidates: &[Candidate]) -> BTreeMap<PathBuf, Vec<RunningProcess>> {
        scan(candidates).processes
    }

    fn pids(found: &BTreeMap<PathBuf, Vec<RunningProcess>>, install: &Path) -> Vec<u32> {
        found
            .get(install)
            .map(|processes| processes.iter().map(|p| p.pid).collect())
            .unwrap_or_default()
    }

    /// A copy of cmd.exe inside `install` that waits on its stdin.
    fn run_copy_of_cmd(install: &Path) -> Running {
        let bin = install.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cmd = bin.join("cmd.exe");
        let system = std::env::var_os("ComSpec").unwrap();
        std::fs::copy(system, &cmd).unwrap();
        Running(
            Command::new(&cmd)
                .args(["/c", "pause"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    /// Writes a batch file into `install` and runs it with the system cmd.exe,
    /// so the executable is outside the install and only the command line
    /// names the script.
    fn run_script(install: &Path) -> Running {
        let bin = install.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = bin.join("tool with space.cmd");
        std::fs::write(&script, "@pause\r\n").unwrap();
        Running(
            Command::new(std::env::var_os("ComSpec").unwrap())
                .arg("/c")
                .arg(&script)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    #[test]
    fn finds_a_process_by_its_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let install = tmp.path().join("installs/tool/1.0.0");
        let idle = tmp.path().join("installs/tool/2.0.0");
        std::fs::create_dir_all(&idle).unwrap();
        let child = run_copy_of_cmd(&install);
        std::thread::sleep(std::time::Duration::from_millis(500));

        let found = scan_processes(&[candidate(&install), candidate(&idle)]);
        assert_eq!(pids(&found, &install), vec![child.0.id()]);
        assert!(!found.contains_key(&idle));
    }

    #[test]
    fn finds_a_script_by_its_command_line_in_any_case() {
        let tmp = tempfile::tempdir().unwrap();
        let install = tmp.path().join("installs/tool/1.0.0");
        let child = run_script(&install);
        std::thread::sleep(std::time::Duration::from_millis(500));

        let upper = PathBuf::from(install.to_string_lossy().to_uppercase());
        let found = scan_processes(&[candidate(&upper)]);
        assert_eq!(pids(&found, &upper), vec![child.0.id()]);
    }

    #[test]
    fn matches_whole_path_components() {
        let tmp = tempfile::tempdir().unwrap();
        let running = tmp.path().join("installs/tool/1.0.10");
        let sibling = tmp.path().join("installs/tool/1.0.1");
        std::fs::create_dir_all(&sibling).unwrap();
        let _child = run_copy_of_cmd(&running);
        std::thread::sleep(std::time::Duration::from_millis(500));

        assert!(!scan_processes(&[candidate(&sibling)]).contains_key(&sibling));
    }

    #[test]
    fn splits_quoted_arguments() {
        let paths = sys::absolute_paths(r#"node "C:\a b\c.js" --flag C:\d\e relative"#);
        assert_eq!(
            paths,
            vec![PathBuf::from(r"C:\a b\c.js"), PathBuf::from(r"C:\d\e")]
        );
    }

    #[test]
    fn splits_escaped_quotes() {
        // An escaped quote does not end the quoted title, so the script that
        // follows is still its own argument.
        let paths = sys::absolute_paths(r#"node --title "a\"b" C:\tools\x\1.0.0\app.js"#);
        assert_eq!(paths, vec![PathBuf::from(r"C:\tools\x\1.0.0\app.js")]);
        // Two backslashes before a quote are one backslash, and the quote
        // closes the argument.
        let paths = sys::absolute_paths(r#""C:\a b\\" C:\d\e"#);
        assert_eq!(
            paths,
            vec![PathBuf::from(r"C:\a b\"), PathBuf::from(r"C:\d\e")]
        );
    }
}
