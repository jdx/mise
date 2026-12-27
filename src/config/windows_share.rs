//! Finding out that a path leads to a Windows network share without opening it.
//!
//! Safe mode loads project config that nobody has reviewed, and such a config, or a link in the
//! checkout, can name `\\server\share\...`. Resolving that path, or only asking whether it
//! exists, contacts the server and signs in to it with the user's account. So safe mode asks
//! here before it looks at a path the project chose. Everything here is `false` on other
//! systems, where a path names no server.

use super::config_file::config_root::is_link;
use super::miserc::startup_dir;
use super::settings::{Settings, SettingsExt, warn_while_loading_settings};
use super::tasks::trust::record_safe_mode_skip;
use crate::file::display_path;
use crate::{dirs, env};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::hash::Hash;
use std::path::{Component, Path, PathBuf, Prefix, absolute};
use std::sync::{LazyLock, Mutex};

/// What a path on a network share starts with.
#[derive(Debug, PartialEq, Eq)]
enum Share {
    /// `\\server\share`, in one spelling.
    Unc(OsString, OsString),
    /// A drive letter the user mapped to a share.
    Drive(u8),
    /// Another device, such as `\\.\pipe`, which can also name a server, or a share not known.
    Device,
}

/// The network share `path` is on, unless this process is already working on it.
fn other_share(path: &Path) -> Option<Share> {
    share_of(path, is_remote_drive)
        .filter(|share| *share == Share::Device || !is_current_share(share))
}

/// The share `path` is on, if any. `is_remote` tells a mapped drive from a local one.
fn share_of(path: &Path, is_remote: impl Fn(u8) -> bool) -> Option<Share> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            let letter = letter.to_ascii_uppercase();
            is_remote(letter).then_some(Share::Drive(letter))
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => Some(Share::Unc(
            server.to_ascii_lowercase(),
            share.to_ascii_lowercase(),
        )),
        // a drive mounted in a folder has no letter
        Prefix::Verbatim(name) if name.to_string_lossy().starts_with("Volume{") => None,
        _ => Some(Share::Device),
    }
}

/// Whether the drive `letter` is mapped to a share, from what Windows knows of its drives. One
/// that Windows cannot tell the kind of, or that has no root, may be a mapping that is not
/// connected, so it counts too.
#[cfg(windows)]
fn is_remote_drive(letter: u8) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    // These are in windows-sys behind another feature.
    const DRIVE_UNKNOWN: u32 = 0;
    const DRIVE_NO_ROOT_DIR: u32 = 1;
    const DRIVE_REMOTE: u32 = 4;
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a wide string that ends in a zero and outlives the call.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    matches!(kind, DRIVE_UNKNOWN | DRIVE_NO_ROOT_DIR | DRIVE_REMOTE)
}

#[cfg(not(windows))]
fn is_remote_drive(_letter: u8) -> bool {
    false
}

/// Whether `share` is one the current directory is on, as written or behind a mapped drive. A
/// project can be on a share itself, such as `\\wsl.localhost\Ubuntu`; the user then uses that one
/// already, and a path that stays on it contacts nobody new. `.miserc.toml` is looked for in the
/// directory `--cd` or `MISE_CD` names before mise changes to it, so that one counts too. This
/// must not read `dirs::CWD`, which would stay at the directory before the change.
fn is_current_share(share: &Share) -> bool {
    let dirs = [
        startup_dir().map(Path::to_path_buf),
        std::env::current_dir().ok(),
    ];
    is_share_of_any(share, dirs.iter().flatten())
}

fn is_share_of_any<'a>(share: &Share, dirs: impl Iterator<Item = &'a PathBuf> + Clone) -> bool {
    static RESOLVED: LazyLock<Mutex<HashMap<PathBuf, Option<Share>>>> =
        LazyLock::new(Default::default);
    let share_of = |dir: &Path| share_of(dir, is_remote_drive);
    if dirs
        .clone()
        .any(|dir| share_of(dir).as_ref() == Some(share))
    {
        return true;
    }
    let mut resolved = RESOLVED.lock().unwrap();
    dirs.into_iter().any(|dir| {
        resolved
            .entry(dir.clone())
            .or_insert_with(|| dir.canonicalize().ok().and_then(|dir| share_of(&dir)))
            .as_ref()
            == Some(share)
    })
}

/// Whether opening `path` on Windows would reach a network share, by its own spelling or
/// through a link on the way. The share the current directory is on does not count.
pub(super) fn leads_to_network_share(path: &Path) -> bool {
    share_led_to(path).is_some()
}

/// Whether `path` can be resolved without contacting a share that resolving `other` does not
/// contact anyway. `other` is a path that may be resolved.
pub(super) fn contacts_no_other_share(path: &Path, other: &Path) -> bool {
    match share_led_to(path) {
        None => true,
        Some(Share::Device) => false,
        Some(share) => {
            share_led_to(other).as_ref() == Some(&share)
                || other
                    .canonicalize()
                    .is_ok_and(|other| share_of(&other, is_remote_drive) == Some(share))
        }
    }
}

/// The network share that opening `path` would reach. The links on the way are read one at a
/// time, as Windows follows them, and none is followed before its target is known to be on a
/// drive. A link that cannot be read counts as [`Share::Device`], a share not known.
fn share_led_to(path: &Path) -> Option<Share> {
    if !cfg!(windows) {
        return None;
    }
    let mut path = path.to_path_buf();
    // as many links as Windows follows in one path
    for _ in 0..=63 {
        // Windows takes out `..` before it looks at any link. This does the same, and reads
        // no file.
        let Ok(spelled) = absolute(&path) else {
            return Some(Share::Device);
        };
        if let Some(share) = other_share(&spelled) {
            return Some(share);
        }
        let mut walked = PathBuf::new();
        let mut components = spelled.components();
        let mut followed = None;
        while let Some(component) = components.next() {
            walked.push(component);
            if !matches!(component, Component::Normal(_)) || !is_link(&walked) {
                continue;
            }
            let (Ok(target), Some(dir)) = (std::fs::read_link(&walked), walked.parent()) else {
                return Some(Share::Device);
            };
            followed = Some(dir.join(target).join(components.as_path()));
            break;
        }
        path = followed?;
    }
    Some(Share::Device)
}

/// Whether config discovery has to ask [`skip_config_on_share`] about the paths it looks for.
pub(crate) fn avoids_network_shares() -> bool {
    cfg!(windows) && Settings::safe_mode()
}

/// Whether safe mode keeps mise from looking at `path`, where it would find a config file, a
/// lockfile or a folder of them, because that leads to a network share. Callers ask this before
/// they look at `path`. What the path holds is then unknown, so nothing may be removed as unused
/// (see [`super::safe_mode_skipped_source`]). Always `false` outside safe mode and for global
/// config.
pub fn skip_config_on_share(path: &Path) -> bool {
    avoids_network_shares() && skip_on_share(path)
}

/// The answer of [`skip_config_on_share`] without a warning or a record of the skip, for a path
/// that was found earlier and is only checked for changes.
pub fn config_is_on_share(path: &Path) -> bool {
    avoids_network_shares() && !is_spelled_as_global(path) && leads_to_network_share(path)
}

/// [`crate::file::desymlink_path`] for the folder of a project that config declares. In safe mode
/// one that leads to a network share is returned as it is.
pub(crate) fn desymlink_project_root(path: &Path) -> PathBuf {
    if skip_config_on_share(path) {
        return path.to_path_buf();
    }
    crate::file::desymlink_path(path)
}

/// [`skip_config_on_share`] for a caller that knows [`avoids_network_shares`]. This asks for no
/// settings, so it can run under a lock that loading them takes.
pub(super) fn skip_on_share(path: &Path) -> bool {
    if is_spelled_as_global(path) {
        return false;
    }
    if !leads_to_network_share(path) {
        note_off_share(path);
        return false;
    }
    // The link itself, so that a linked `.mise` is reported once and not for each file mise
    // looks for in it.
    let link = path
        .ancestors()
        .take_while(|dir| leads_to_network_share(dir))
        .last()
        .unwrap_or(path);
    record_safe_mode_skip(|| format!("{}, which leads to a network share", display_path(link)));
    // Discovery also runs before the logger is up.
    warn_while_loading_settings(format!(
        "ignoring {}: it leads to a network share and safe mode (MISE_SAFE=1) is on; replace the link with the files to use them in safe mode",
        display_path(link)
    ));
    true
}

/// The paths of config and watched files this process found to lead to no share before it looked at
/// them.
static FOUND_OFF_SHARE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Keeps for [`moved_to_share`] that `path` leads to no share. Does nothing on other systems.
pub(super) fn note_off_share(path: &Path) {
    if cfg!(windows) {
        FOUND_OFF_SHARE.lock().unwrap().insert(path.to_path_buf());
    }
}

/// Whether safe mode must not look at `path` because it became a link to a network share since
/// this process looked there for config or a watched file, say through a checkout. A file that was on a share
/// already has not moved: one the user put there, or config loaded before the global `safe`
/// setting was read.
pub fn moved_to_share(path: &Path) -> bool {
    config_is_on_share(path) && FOUND_OFF_SHARE.lock().unwrap().contains(path)
}

/// Whether `path` is global or system config or a lockfile of it, by its spelling, or a folder on
/// the way there. The user chose where those lead, and finding out by resolving `path` is what
/// must not happen. A folder deeper in the global config folder can be a checkout, so only what
/// discovery reads there counts, and nothing that a `..` can take out of there again.
fn is_spelled_as_global(path: &Path) -> bool {
    if [
        &*env::MISE_GLOBAL_CONFIG_FILE,
        &*env::MISE_SYSTEM_CONFIG_FILE,
    ]
    .into_iter()
    .flatten()
    .any(|file| file.starts_with(path) || is_lockfile_beside(path, file))
    {
        return true;
    }
    [*dirs::CONFIG, *dirs::SYSTEM_CONFIG]
        .into_iter()
        .any(|global| {
            global.starts_with(path)
                || path.strip_prefix(global).is_ok_and(|rest| {
                    rest.components()
                        .all(|part| matches!(part, Component::Normal(_)))
                        && (rest.components().count() == 1 || rest.starts_with("conf.d"))
                })
        })
}

/// Whether `path` is named like a lockfile (`mise.lock`, `mise.staging.lock`) next to `config`.
fn is_lockfile_beside(path: &Path, config: &Path) -> bool {
    path.parent() == config.parent()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("mise.") && name.ends_with(".lock"))
}

/// What a walk does with an entry, see [`walk_reaches_network_share`].
pub(super) enum Visit<S> {
    /// Leaves it alone.
    Skip,
    /// Finds out what it is, which follows a link.
    Look,
    /// Goes through it if it is a folder. `S` is all that decides what the walk does below it.
    Enter(S),
}

/// Whether a walk of the folder `path`, links to other folders included, would reach a network
/// share. `visit` says what the walk does with an entry, given by its names below `path`, and
/// `opens` gives the names it opens in a folder without listing it: Windows finds a folder by
/// more names than the one it lists, as in another case or shortened to 8 characters. In
/// a folder that cannot be listed, only those names count. Also `true` when a folder cannot be
/// resolved, or there are more than `limit` entries to look at.
pub(super) fn walk_reaches_network_share<S: Eq + Hash>(
    path: &Path,
    limit: usize,
    opens: impl Fn(&[String]) -> Vec<String>,
    visit: impl Fn(&[String]) -> Visit<S>,
) -> bool {
    if !cfg!(windows) {
        return false;
    }
    if leads_to_network_share(path) {
        return true;
    }
    let mut visited = 0;
    // Links can lead back to a folder. It is gone through again only when the walk would do
    // something else there.
    let mut seen = HashSet::new();
    let mut folders = vec![(path.to_path_buf(), vec![], None)];
    while let Some((folder, names, state)) = folders.pop() {
        let resolved = match folder.canonicalize() {
            Ok(resolved) => resolved,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            // what is in it can still be opened by name
            Err(_) => return true,
        };
        if !seen.insert((resolved, state)) {
            continue;
        }
        for name in opens(&names) {
            let path = folder.join(&name);
            if leads_to_network_share(&path) {
                return true;
            }
            let mut names = names.clone();
            names.push(name);
            if let Visit::Enter(state) = visit(&names)
                && path.is_dir()
            {
                folders.push((path, names, Some(state)));
            }
        }
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > limit {
                return true;
            }
            let mut names = names.clone();
            names.push(entry.file_name().to_string_lossy().into_owned());
            let state = match visit(&names) {
                Visit::Skip => continue,
                Visit::Look => None,
                Visit::Enter(state) => Some(state),
            };
            let path = entry.path();
            if is_link(&path) && leads_to_network_share(&path) {
                return true;
            }
            if state.is_some() && path.is_dir() {
                folders.push((path, names, state));
            }
        }
    }
    false
}

/// [`walk_reaches_network_share`] for a walk through everything below `path` that follows links
/// and does not go into hidden folders.
pub(super) fn tree_reaches_network_share(path: &Path, limit: usize) -> bool {
    walk_reaches_network_share(
        path,
        limit,
        |_| vec![],
        |names| match names.last().is_some_and(|name| name.starts_with('.')) {
            true => Visit::Look,
            false => Visit::Enter(()),
        },
    )
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::fs::{symlink_dir, symlink_file};

    #[test]
    fn a_network_share_is_told_from_a_drive() {
        let names_network_share = |path: &Path| other_share(path).is_some();
        assert!(names_network_share(Path::new(r"\\server\share\a.toml")));
        assert!(names_network_share(Path::new("//server/share/a.toml")));
        assert!(names_network_share(Path::new(
            r"\\?\UNC\server\share\a.toml"
        )));
        assert!(!names_network_share(Path::new(r"C:\shared\a.toml")));
        assert!(!names_network_share(Path::new(r"\\?\Volume{0-1}\a.toml")));
        assert!(!names_network_share(Path::new("shared/a.toml")));
    }

    #[test]
    fn the_share_of_any_directory_in_use_is_allowed() {
        let of = |path: &str| share_of(Path::new(path), |_| false).unwrap();
        // the directory mise was started in, and the one `--cd` names
        let dirs = [std::env::temp_dir(), r"\\server\share\project".into()];
        assert!(is_share_of_any(&of(r"\\Server\share\other"), dirs.iter()));
        assert!(!is_share_of_any(&of(r"\\server\private"), dirs[..1].iter()));
    }

    #[test]
    fn a_lockfile_beside_a_named_global_config_is_global() {
        let config = Path::new(r"\\server\share\config.toml");
        for name in ["mise.lock", "mise.local.lock", "mise.staging.lock"] {
            assert!(is_lockfile_beside(&config.with_file_name(name), config));
        }
        for other in [
            r"\\server\share\mise.toml",
            r"\\server\share\sub\mise.lock",
            r"C:\project\mise.lock",
        ] {
            assert!(!is_lockfile_beside(Path::new(other), config), "{other}");
        }
    }

    #[test]
    fn a_link_target_with_parent_folders_is_followed_like_windows_does() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("real")).unwrap();
        if symlink_dir(r"\\mise-test.invalid\share", root.join("share")).is_err() {
            return; // this account may not create symlinks
        }
        let spelled = root.to_string_lossy();
        for (name, target) in [
            ("absolute", format!(r"{spelled}\real\..\share\x")),
            ("relative", r"real\..\share\x".to_string()),
            ("verbatim", format!(r"\\?\{spelled}\real\..\share\x")),
        ] {
            symlink_file(target, root.join(name)).unwrap();
            assert!(leads_to_network_share(&root.join(name)), "{name}");
        }
    }

    #[test]
    fn a_share_has_one_spelling() {
        let of = |path: &str| share_of(Path::new(path), |letter| letter == b'Z');
        let share = of(r"\\Server\Share\a");
        assert!(share.is_some());
        assert_eq!(share, of(r"\\?\UNC\server\share\b"));
        assert_ne!(share, of(r"\\server\other\a"));
        assert_eq!(of(r"C:\a"), None);
        assert_eq!(of(r"z:\a"), Some(Share::Drive(b'Z')));
        assert_eq!(of(r"\\?\Z:\a"), Some(Share::Drive(b'Z')));
        assert_eq!(of(r"\\?\GLOBALROOT\Device\Mup\server"), Some(Share::Device));
    }

    #[test]
    fn a_drive_letter_not_in_use_may_be_a_mapping() {
        let missing = |letter: &u8| !Path::new(&format!("{}:/", char::from(*letter))).exists();
        let Some(letter) = (b'D'..=b'Z').rev().find(missing) else {
            return;
        };
        let path = format!("{}:/a.toml", char::from(letter));
        assert!(leads_to_network_share(Path::new(&path)));
        assert!(!leads_to_network_share(&std::env::temp_dir()));
    }

    #[test]
    fn a_share_already_in_use_may_be_followed() {
        let local = tempfile::tempdir().unwrap();
        let of =
            |path: &str, other: &str| contacts_no_other_share(Path::new(path), Path::new(other));
        let share = r"\\mise-test.invalid\share\a";
        assert!(of(share, r"\\mise-test.invalid\share\b"));
        assert!(!of(share, r"\\mise-test.invalid\other\b"));
        assert!(!contacts_no_other_share(Path::new(share), local.path()));
        assert!(contacts_no_other_share(local.path(), local.path()));
    }

    #[test]
    fn a_junction_on_the_way_to_a_network_share_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("real")).unwrap();
        std::fs::create_dir(root.join("tasks")).unwrap();
        for junction in ["junction", r"tasks\junction"] {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(root.join(junction))
                .arg(root.join("real"))
                .output()
                .unwrap();
            assert!(made.status.success(), "mklink /J failed");
        }
        let tasks = root.join("tasks");
        assert!(!leads_to_network_share(&root.join(r"junction\share")));
        assert!(!tree_reaches_network_share(&tasks, 100));
        if symlink_dir(r"\\mise-test.invalid\share", root.join(r"real\share")).is_err() {
            return; // this account may not create symlinks
        }
        assert!(leads_to_network_share(&root.join(r"junction\share")));
        assert!(leads_to_network_share(&root.join(r"junction\share\a")));
        assert!(tree_reaches_network_share(&tasks, 100));
    }

    #[test]
    fn a_link_to_a_network_share_is_found_without_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("real")).unwrap();
        std::fs::write(root.join("real/a.toml"), "").unwrap();
        // no such server: following one of these links would fail, and take seconds
        let share = r"\\mise-test.invalid\share";
        if symlink_file(format!(r"{share}\a.toml"), root.join("file.toml")).is_err() {
            return; // this account may not create symlinks
        }
        symlink_dir(share, root.join("dir")).unwrap();
        symlink_file("file.toml", root.join("chain.toml")).unwrap();
        symlink_dir("real", root.join("inside")).unwrap();
        symlink_file(r"inside\..\file.toml", root.join("dots.toml")).unwrap();
        symlink_file("loop.toml", root.join("loop.toml")).unwrap();
        for path in [
            "file.toml",
            "dir/a.toml",
            "chain.toml",
            "real/../file.toml",
            "inside/../dir/a.toml",
            "dots.toml",
            "loop.toml",
        ] {
            assert!(leads_to_network_share(&root.join(path)), "{path}");
        }
        for path in [
            "real/a.toml",
            "inside/a.toml",
            "absent/a.toml",
            "dir/../real/a.toml",
        ] {
            assert!(!leads_to_network_share(&root.join(path)), "{path}");
        }
    }

    #[test]
    fn a_link_opened_by_name_is_found_without_the_listing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("inner")).unwrap();
        let share = r"\\mise-test.invalid\share";
        if symlink_dir(share, root.join("inner").join("remote")).is_err() {
            return; // this account may not create symlinks
        }
        // Nothing that is listed counts, as in folders that cannot be listed.
        let reaches = |opened: [&str; 2]| {
            walk_reaches_network_share(
                root,
                100,
                |names| {
                    let next = opened.get(names.len());
                    next.map(|name| name.to_string()).into_iter().collect()
                },
                |names| match names.iter().zip(opened).all(|(name, open)| name == open) {
                    true => Visit::Enter(()),
                    false => Visit::Skip,
                },
            )
        };
        // Windows lists neither of these spellings.
        assert!(reaches(["INNER", "REMOTE"]));
        assert!(!reaches(["INNER", "other"]));
        assert!(!reaches(["other", "REMOTE"]));
    }

    #[test]
    fn a_link_to_a_network_share_is_found_below_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for folder in ["plain/sub", "tasks", "other"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        // each links to the other
        if symlink_dir(root.join("other"), root.join("tasks/other")).is_err() {
            return; // this account may not create symlinks
        }
        symlink_dir(root.join("tasks"), root.join("other/tasks")).unwrap();
        assert!(!tree_reaches_network_share(&root.join("plain"), 100));
        assert!(!tree_reaches_network_share(&root.join("tasks"), 100));
        assert!(!tree_reaches_network_share(&root.join("absent"), 100));
        assert!(tree_reaches_network_share(&root.join("tasks"), 1));

        // A hidden folder is not gone into, but a hidden link is followed.
        std::fs::create_dir(root.join("plain/.cache")).unwrap();
        let share = r"\\mise-test.invalid\share";
        symlink_dir(share, root.join("plain/.cache/share")).unwrap();
        assert!(!tree_reaches_network_share(&root.join("plain"), 100));
        std::fs::create_dir(root.join("hidden")).unwrap();
        symlink_dir(share, root.join("hidden/.share")).unwrap();
        assert!(tree_reaches_network_share(&root.join("hidden"), 100));

        symlink_dir(share, root.join("other/share")).unwrap();
        assert!(tree_reaches_network_share(&root.join("tasks"), 100));
        assert!(!tree_reaches_network_share(&root.join("plain"), 100));
    }
}
