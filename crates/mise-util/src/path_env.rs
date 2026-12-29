use crate::dirs;
use mise_settings::Settings;
use std::collections::HashSet;
use std::env::{join_paths, split_paths};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct PathEnv {
    /// Directories of an explicitly selected environment that goes above everything mise
    /// composes, such as a flake development shell's. They lead the PATH, ahead of the
    /// command wrappers.
    lead: Vec<PathBuf>,
    /// The command-wrapper directory, when [`Self::add_command_wrappers`] put it there. It leads
    /// the PATH, ahead of `pre`.
    wrappers: Vec<PathBuf>,
    pre: Vec<PathBuf>,
    mise: Vec<PathBuf>,
    marked: Vec<PathBuf>,
    post: Vec<PathBuf>,
}

impl Default for PathEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl PathEnv {
    pub fn new() -> Self {
        Self {
            lead: Vec::new(),
            wrappers: Vec::new(),
            pre: Vec::new(),
            mise: Vec::new(),
            marked: Vec::new(),
            post: Vec::new(),
        }
    }

    /// A PATH mise built for a child process, to add more directories to. The command-wrapper
    /// directory keeps the lead it has there: what [`Self::add`] adds goes behind it, even when
    /// that PATH has no shims directory to mark where mise's entries end. A wrapper directory
    /// that does not lead the PATH is treated as an inherited entry.
    pub fn from_child_path(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        Self::from_child_path_with_leading(paths, std::iter::empty())
    }

    /// Like [`Self::from_child_path`], when an explicit leading layer (such as a flake
    /// development shell) was placed ahead of the command wrappers by [`Self::add_leading`].
    /// Only entries matching `leading` at the front of `paths` are kept in the leading tier;
    /// a non-leading wrapper directory is still treated as an inherited entry.
    pub fn from_child_path_with_leading(
        paths: impl IntoIterator<Item = PathBuf>,
        leading: impl IntoIterator<Item = PathBuf>,
    ) -> Self {
        let mut seen = HashSet::new();
        let expected_lead: Vec<PathBuf> = leading
            .into_iter()
            .filter(|p| seen.insert(p.clone()))
            .collect();
        let mut paths = paths.into_iter().peekable();
        let mut lead = Vec::new();
        for expected in &expected_lead {
            if let Some(matched) = paths.next_if(|p| p == expected) {
                lead.push(matched);
            } else {
                break;
            }
        }
        // Exact match: mise wrote this entry from the same value.
        let wrappers = paths.next_if(|path| *path == *dirs::COMMAND_WRAPPERS);
        let mut path_env = Self::from_iter(paths);
        path_env.lead = lead;
        path_env.wrappers.extend(wrappers);
        path_env
    }

    /// Add a directory mise manages. It goes behind the inherited entries that precede the
    /// mise shims directory, which the user put ahead of mise on purpose.
    pub fn add(&mut self, path: PathBuf) {
        for part in split_paths(&path) {
            self.mise.push(part);
        }
    }

    /// Put the command-wrapper directory at the head of the PATH, ahead of the inherited
    /// entries that precede the mise shims directory. A wrapper replaces a command by name, so
    /// it has to win over a directory holding the real one wherever that directory sits, such
    /// as a `~/.cargo/bin` listed before the shims. `mise x -- cargo` already looks wrappers up
    /// first; this keeps a `cargo` that a child shell or build tool looks up on the same answer.
    ///
    /// Only for the PATH a project's commands run with. An install or a hook builds its PATH
    /// with [`Self::add`], which leaves the wrapper directory where its caller listed it, so
    /// a wrapper does not get ahead of the tool being installed or its dependencies.
    pub fn add_command_wrappers(&mut self) {
        self.wrappers.push(dirs::COMMAND_WRAPPERS.clone());
    }

    /// Put a directory at the very head of the PATH, ahead of the command wrappers and every
    /// inherited entry: for an environment the user selected explicitly as the top layer.
    pub fn add_leading(&mut self, path: PathBuf) {
        self.lead.push(path);
    }

    /// First occurrence wins; later exact duplicates are dropped. A later duplicate of
    /// an earlier PATH entry can never win a lookup, so removing it changes nothing for
    /// resolution — but it keeps stale copies left by a previous activation (a session
    /// that inherited PATH without the `__MISE_*` state vars) from surfacing in every
    /// computed environment: `mise env`/`mise x` child PATHs and `mise doctor`'s `path:`
    /// section (#5397). mise re-adds its managed dirs on each activation, so the fresh
    /// copy in `mise` outranks a stale one in `post` and supplies the surviving entry.
    ///
    /// Only for environments mise computes — children and display. A surface that hands
    /// PATH back to the user's live shell must use [`Self::join_verbatim`] instead:
    /// user-owned duplicates there are preserved exactly as written.
    pub fn to_vec(&self) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        self.lead
            .iter()
            .chain(self.wrappers.iter())
            .chain(self.pre.iter())
            .chain(self.mise.iter())
            .chain(self.post.iter())
            .filter(|p| seen.insert(*p))
            .map(|p| p.to_path_buf())
            .collect()
    }

    /// Report an entry that was placed among the inherited ones, rather than added
    /// ahead of them, as mise-managed. Its position is unchanged.
    pub fn mark_managed(&mut self, path: PathBuf) {
        self.marked.push(path);
    }

    /// The entries added through [`Self::add`] or [`Self::add_command_wrappers`], or reported
    /// through [`Self::mark_managed`], in the order they appear in [`Self::to_vec`]. An entry that was already on the PATH keeps its place
    /// in the result, so a directory mise moved forward is still reported.
    pub fn managed_entries(&self) -> Vec<PathBuf> {
        let managed: HashSet<&PathBuf> = self
            .lead
            .iter()
            .chain(self.wrappers.iter())
            .chain(self.mise.iter())
            .chain(self.marked.iter())
            .collect();
        self.to_vec()
            .into_iter()
            .filter(|p| managed.contains(p))
            .collect()
    }

    pub fn join(&self) -> OsString {
        let joined = join_paths(self.to_vec()).unwrap();
        warn_if_cmd_ignores_path(&joined);
        joined
    }
}

impl Display for PathEnv {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.join().to_string_lossy())
    }
}

impl FromIterator<PathBuf> for PathEnv {
    fn from_iter<T: IntoIterator<Item = PathBuf>>(paths: T) -> Self {
        let mut post: Vec<PathBuf> = paths.into_iter().collect();
        let pre = post.drain(..entries_ahead_of_mise(&post)).collect();
        Self {
            pre,
            post,
            ..Self::new()
        }
    }
}

/// How many leading entries of an inherited PATH [`PathEnv::from_iter`] keeps ahead of the
/// directories mise adds: the ones before the first mise shims directory, which the user put
/// ahead of mise on purpose. Every later entry, and every entry of a PATH with no shims
/// directory (or with `activate_aggressive`), goes behind them.
pub fn entries_ahead_of_mise(paths: &[PathBuf]) -> usize {
    if Settings::get().activate_aggressive {
        return 0;
    }
    let shims = crate::file::ShimsDirs::current();
    paths
        .iter()
        .position(|path| shims.contains(path))
        .unwrap_or(0)
}

impl PathEnv {
    pub fn from_path_str(path: &str) -> Self {
        Self::from_iter(split_paths(path))
    }
}

impl FromStr for PathEnv {
    type Err = jdx_err::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_path_str(s))
    }
}

/// All mise-managed install dirs: the primary install dir plus any shared/system
/// install dirs (`MISE_SHARED_INSTALL_DIRS` and the system installs dir) that
/// `env::find_in_shared_installs` resolves tool runtime paths into. Computed once
/// and passed to [`is_mise_install_path`] so the per-PATH-entry check stays cheap.
pub fn mise_install_dirs() -> Vec<PathBuf> {
    let mut install_dirs = vec![dirs::INSTALLS.to_path_buf()];
    if *dirs::INSTALL_STORE != *dirs::INSTALLS {
        install_dirs.push(dirs::INSTALL_STORE.to_path_buf());
    }
    install_dirs.extend(crate::env::shared_install_dirs());
    install_dirs
}

/// Whether `path` is under one of `install_dirs` (see [`mise_install_dirs`]),
/// checked both literally and via canonicalized paths. Such dirs are mise-managed,
/// so a stale one left on PATH (e.g. carried in from a frozen env snapshot) must
/// not outrank the version the current toolset selects. Shared by hook-env
/// reactivation (#10162) and the `mise x`/`run`/`env` child PATH (#10345).
pub fn is_mise_install_path(path: &std::path::Path, install_dirs: &[PathBuf]) -> bool {
    let store = &*dirs::INSTALL_STORE;
    let separate_store = *store != *dirs::INSTALLS;
    let canonical_store = || crate::file::canonicalize_cached(store);
    // In a separate install store only the installations count: the store may be
    // a directory that holds other things too.
    let within = |dir: &std::path::Path, path: &std::path::Path, is_store: bool| match path
        .strip_prefix(dir)
    {
        Ok(rest) if is_store => rest
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .is_some_and(is_installation_name),
        Ok(_) => true,
        Err(_) => false,
    };
    if install_dirs
        .iter()
        .any(|d| within(d, path, separate_store && d == store))
    {
        return true;
    }
    let Some(path) = crate::file::canonicalize_path_entry(path) else {
        return false;
    };
    install_dirs.iter().any(|d| {
        crate::file::canonicalize_cached(d).is_some_and(|canonical| {
            let is_store =
                separate_store && (d == store || Some(&canonical) == canonical_store().as_ref());
            within(&canonical, &path, is_store)
        })
    })
}

/// Whether `name` has the shape of an identity-layout installation directory,
/// `<label>-<hash>`: 8 base32 characters, more after a name collision, and at
/// most a whole digest (as the install layout's own check).
fn is_installation_name(name: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(label, hash)| {
        !label.is_empty()
            && (8..=52).contains(&hash.len())
            && hash
                .bytes()
                .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    })
}

/// Past this many UTF-16 code units, `cmd.exe` ignores an inherited environment variable
/// outright — the whole value, not just the tail — so everything that was found through
/// PATH stops resolving at once. Programs in the system directory keep working, since
/// `cmd.exe` finds those without consulting PATH, which is what makes the failure look
/// arbitrary. Microsoft documents it in KB 830473, whose "Applies to" stops at Windows 7 /
/// Server 2008 R2 / 2012 R2 and hedges with "as appropriate to the operating system";
/// measured to still hold on Windows 11 26200, where a program outside System32 resolves
/// at 8184 and is not found at 8239.
///
/// <https://learn.microsoft.com/en-us/troubleshoot/windows-client/shell-experience/command-line-string-limitation>
pub const WINDOWS_CMD_PATH_LIMIT: usize = 8191;

/// Windows counts a variable in UTF-16 code units. `encode_utf16` gives exactly that on any
/// platform, where `OsStr::len` would give WTF-8 bytes and over-count every non-ASCII path.
pub fn path_len_utf16(path: &OsStr) -> usize {
    path.to_string_lossy().encode_utf16().count()
}

/// Whether a PATH of `len` UTF-16 code units would be ignored by `cmd.exe`. Pure, so the
/// boundary is unit-testable everywhere; only the caller is platform-gated.
pub fn cmd_would_ignore_path(len: usize) -> bool {
    cfg!(windows) && len > WINDOWS_CMD_PATH_LIMIT
}

/// Keyed on the condition rather than on the message. `warn_once!` dedups on formatted
/// text, and a single `hook-env` run measures two different PATHs — the computed toolset
/// environment and the shell's own — so the length embedded in the message would differ
/// and the same problem would be reported twice.
static WARNED_CMD_PATH_LIMIT: AtomicBool = AtomicBool::new(false);

/// Warn when a PATH mise computed is long enough for `cmd.exe` to drop. What follows
/// otherwise is opaque: `npm`, `npx` and batch scripts stop finding anything they look up
/// on PATH, with nothing naming PATH, cmd.exe, or mise.
///
/// At most once per **invocation**, which is not once per user-visible event: under
/// `mise activate`, `hook-env` is a fresh process on every prompt, so a PATH left over the
/// limit warns on every prompt. Whether that is the right cadence is an open question on
/// this PR.
fn warn_if_cmd_ignores_path(path: &OsStr) {
    let len = path_len_utf16(path);
    if !cmd_would_ignore_path(len) {
        return;
    }
    if WARNED_CMD_PATH_LIMIT.swap(true, Ordering::Relaxed) {
        return;
    }
    warn!(
        "PATH is {} characters, longer than the {} cmd.exe accepts. cmd.exe ignores an \
         inherited variable that long outright, so anything run through it — npm, npx, batch \
         scripts — stops finding whatever it looks up on PATH: \
         https://mise.jdx.dev/troubleshooting.html#path-limits",
        len, WINDOWS_CMD_PATH_LIMIT
    );
}

/// [`warn_if_cmd_ignores_path`] for a PATH assembled outside [`PathEnv`]. `hook-env` builds
/// the shell's own PATH by hand, and that copy — not a computed child environment — is what
/// breaks a tool the user starts directly from an activated shell.
pub fn warn_if_cmd_ignores_path_str(path: &str) {
    warn_if_cmd_ignores_path(OsStr::new(path));
}

// Platform-neutral, unlike `tests` below: dedup touches no filesystem and joins nothing,
// so these also run in the windows-unit job.
#[cfg(test)]
mod dedup_tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn leading_entries_go_ahead_of_the_wrappers_and_the_inherited_path() {
        let mut path_env = PathEnv::from_iter(["/usr/bin", "/shell/bin"].map(PathBuf::from));
        path_env.add_command_wrappers();
        path_env.add("/tool".into());
        path_env.add_leading("/shell/bin".into());
        let mut expected = vec![PathBuf::from("/shell/bin"), dirs::COMMAND_WRAPPERS.clone()];
        expected.extend(["/tool", "/usr/bin"].map(PathBuf::from));
        assert_eq!(path_env.to_vec(), expected);
        assert_eq!(path_env.managed_entries()[0], PathBuf::from("/shell/bin"));
    }

    #[test]
    fn to_vec_drops_later_exact_duplicates() {
        // The reactivation residue shape from #5397: a stale copy of a mise-managed dir
        // sits in the inherited PATH (post), and mise adds a fresh copy (mise). The fresh
        // copy comes first in pre+mise+post order, so it wins and the stale one drops.
        let mut path_env = PathEnv::from_iter(
            ["/stale-extra", "/usr/bin", "/stale-extra", "/bin"].map(PathBuf::from),
        );
        path_env.add("/stale-extra".into());
        path_env.add("/tool".into());
        assert_eq!(
            path_env.to_vec(),
            ["/stale-extra", "/tool", "/usr/bin", "/bin"].map(PathBuf::from)
        );
    }

    #[test]
    fn to_vec_dedups_by_path_components_not_bytes() {
        // `PathBuf` equality is component-wise, so a trailing-separator variant is the
        // same entry (`/dir/` == `/dir`) and collapses too — those resolve to identical
        // lookups, so dropping one is still semantics-preserving. The casing of a normal
        // component is compared byte-wise and is NOT collapsed, on every platform
        // including Windows: whether `/Dir` and `/dir` are the same place is a filesystem
        // property mise does not assume.
        let path_env = PathEnv::from_iter(["/dir", "/dir/", "/Dir", "/dir-2"].map(PathBuf::from));
        assert_eq!(
            path_env.to_vec(),
            ["/dir", "/Dir", "/dir-2"].map(PathBuf::from)
        );
    }

    /// The prefix is the one component Windows compares case-insensitively, so
    /// drive-letter variants *are* one entry and do collapse. Pinned because it is the
    /// exception to the case rule above rather than a contradiction of it — the two are
    /// easy to conflate when reading `to_vec()`.
    #[cfg(windows)]
    #[test]
    fn to_vec_collapses_drive_letter_case() {
        let path_env = PathEnv::from_iter([r"C:\x", r"c:\x", r"C:\y"].map(PathBuf::from));
        assert_eq!(path_env.to_vec(), [r"C:\x", r"C:\y"].map(PathBuf::from));
    }

    /// The boundary itself, since the constant is the whole point of the check. Measured on
    /// Windows 11 26200: a program outside System32 resolves with a PATH of 8184 and is not
    /// found at 8239, so the limit sits between them and the value below is inclusive.
    #[test]
    fn cmd_would_ignore_path_at_the_boundary() {
        assert!(!cmd_would_ignore_path(0));
        assert!(!cmd_would_ignore_path(WINDOWS_CMD_PATH_LIMIT));
        assert_eq!(
            cmd_would_ignore_path(WINDOWS_CMD_PATH_LIMIT + 1),
            cfg!(windows),
            "the limit is a cmd.exe property, so it must never fire off Windows"
        );
    }

    /// Windows counts UTF-16 code units. Counting `OsStr` bytes instead would treat a
    /// three-byte UTF-8 character as three, and warn about a PATH cmd.exe accepts.
    #[test]
    fn path_len_is_utf16_units_not_bytes() {
        let s = "あ".repeat(WINDOWS_CMD_PATH_LIMIT);
        assert_eq!(path_len_utf16(OsStr::new(&s)), WINDOWS_CMD_PATH_LIMIT);
        assert!(
            s.len() > WINDOWS_CMD_PATH_LIMIT,
            "byte length must differ, or this test proves nothing"
        );
        assert!(!cmd_would_ignore_path(path_len_utf16(OsStr::new(&s))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_installation_name() {
        assert!(is_installation_name("node-k7m3q2vd"));
        assert!(is_installation_name("aqua-jqlang-jq-a2ylggky"));
        assert!(!is_installation_name("bin"));
        assert!(!is_installation_name("shims"));
        assert!(!is_installation_name("node-K7M3Q2VD"));
        assert!(!is_installation_name("node-k7m3q2v"));
        // lengthened after a collision
        assert!(is_installation_name("node-k7m3q2vdab"));
        assert!(!is_installation_name("-k7m3q2vd"));
    }

    #[test]
    fn from_child_path_preserves_leading_and_wrapper_tiers() {
        let flake = PathBuf::from("/flake/bin");
        let wrappers = dirs::COMMAND_WRAPPERS.clone();
        let task_dir = PathBuf::from("/task/bin");
        let system = PathBuf::from("/usr/bin");

        let mut path_env = PathEnv::from_child_path_with_leading(
            [flake.clone(), wrappers.clone(), system.clone()],
            [flake.clone()],
        );
        path_env.add(task_dir.clone());
        assert_eq!(
            path_env.to_vec(),
            vec![flake, wrappers.clone(), task_dir.clone(), system.clone()],
            "leading flake entries and wrappers must stay ahead of task _.path additions"
        );

        // Without an explicit leading layer, a non-leading wrapper directory is inherited.
        let mut inherited =
            PathEnv::from_child_path([system.clone(), wrappers.clone(), PathBuf::from("/bin")]);
        inherited.add(task_dir.clone());
        assert_eq!(
            inherited.to_vec(),
            vec![task_dir, system, wrappers, PathBuf::from("/bin")],
            "inherited entries before a non-leading wrapper must not become a leading tier"
        );
    }
}
