//! Linux mount points as seen from the current process.
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// One line of `/proc/self/mountinfo`.
#[derive(Clone)]
pub(crate) struct MountLine<'a> {
    device: &'a [u8],
    root: &'a [u8],
    id: &'a [u8],
    parent: &'a [u8],
    pub(crate) mount_point: PathBuf,
    pub(crate) fstype: &'a OsStr,
    super_options: &'a [u8],
}

impl MountLine<'_> {
    /// The directory of the filesystem that is mounted.
    pub(crate) fn root(&self) -> PathBuf {
        unescape(self.root)
    }

    pub(crate) fn has_super_option(&self, name: &str) -> bool {
        self.super_options
            .split(|b| *b == b',')
            .any(|option| option == name.as_bytes())
    }
}

/// The mounts listed in `/proc/self/mountinfo` that paths still lead to.
pub(crate) fn visible(mountinfo: &[u8]) -> Vec<MountLine<'_>> {
    let lines: Vec<_> = mountinfo
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|b| *b == b' ');
            let id = fields.next()?;
            let parent = fields.next()?;
            let device = fields.next()?;
            let root = fields.next()?;
            let mount_point = unescape(fields.next()?);
            // Optional fields end with a lone `-`, and the filesystem type follows it.
            let mut fields = fields.skip_while(|f| *f != b"-").skip(1);
            let fstype = fields.next()?;
            // The source comes between them.
            let super_options = fields.nth(1).unwrap_or_default();
            Some(MountLine {
                id,
                parent,
                device,
                root,
                mount_point,
                fstype: OsStr::from_bytes(fstype),
                super_options,
            })
        })
        .collect();
    let by_id: HashMap<_, _> = lines.iter().map(|line| (line.id, line)).collect();
    let mut children: HashMap<_, Vec<_>> = HashMap::new();
    // The root of a namespace can name itself as its parent.
    for line in lines.iter().filter(|line| line.id != line.parent) {
        children.entry(line.parent).or_default().push(line);
    }
    lines
        .iter()
        .filter(|line| !is_hidden(line, &by_id, &children))
        .cloned()
        .collect()
}

/// Whether another mount covers `line`: one made over it at the same point, or one made over a
/// directory above it or above a mount it sits in.
fn is_hidden(
    line: &MountLine,
    by_id: &HashMap<&[u8], &MountLine>,
    children: &HashMap<&[u8], Vec<&MountLine>>,
) -> bool {
    let children_of = |id| children.get(id).into_iter().flatten();
    if children_of(line.id).any(|over| over.mount_point == line.mount_point) {
        return true;
    }
    std::iter::successors(Some(line), |line| by_id.get(line.parent).copied())
        // The table is a tree, but do not loop forever on one that is not.
        .take(by_id.len())
        .any(|line| {
            children_of(line.parent).any(|other| {
                other.mount_point != line.mount_point
                    && line.mount_point.starts_with(&other.mount_point)
            })
        })
}

/// The mount table writes space, tab, newline and backslash as `\` and three octal digits.
fn unescape(field: &[u8]) -> PathBuf {
    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&first, tail)) = rest.split_first() {
        let escaped = (first == b'\\')
            .then(|| tail.get(..3))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match escaped {
            Some(byte) => {
                bytes.push(byte);
                rest = &tail[3..];
            }
            None => {
                bytes.push(first);
                rest = tail;
            }
        }
    }
    PathBuf::from(OsString::from_vec(bytes))
}

/// Compare filesystem-relative paths. A bind of a subdirectory can hide
/// every ancestor of its source from both canonicalize and inode walks.
pub(crate) fn contains(directory: &Path, path: &Path) -> std::io::Result<bool> {
    let table = std::fs::read("/proc/self/mountinfo")?;
    contains_in(&visible(&table), directory, path)
}

fn contains_in(mounts: &[MountLine<'_>], directory: &Path, path: &Path) -> std::io::Result<bool> {
    let locate = |p: &Path| {
        let mount = mounts
            .iter()
            .filter(|m| p.starts_with(&m.mount_point))
            .max_by_key(|m| m.mount_point.as_os_str().len())
            .ok_or_else(|| std::io::Error::other("path absent from Linux mount table"))?;
        let suffix = p
            .strip_prefix(&mount.mount_point)
            .expect("matching mount point");
        Ok::<_, std::io::Error>((mount.device, mount.root().join(suffix)))
    };
    let (device, root) = locate(directory)?;
    let (target_device, target) = locate(path)?;
    if device == target_device && target.starts_with(root) {
        return Ok(true);
    }
    // Recursive removal can also descend into a bind under the directory.
    Ok(mounts.iter().any(|m| {
        if !m.mount_point.starts_with(directory) || m.device != target_device {
            return false;
        }
        let bound = m.root();
        target.starts_with(&bound) || bound.starts_with(&target)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_mounts_preserve_hidden_ancestry() -> std::io::Result<()> {
        let table = visible(
            b"\
1 1 8:1 / / rw - ext4 /dev/sda1 rw
2 1 8:1 /users/long\\040name /home rw - ext4 /dev/sda1 rw
3 1 8:1 /users/long\\040name/data/shared /short rw - ext4 /dev/sda1 rw
4 1 8:2 /users/long\\040name/data/shared /other rw - ext4 /dev/sda2 rw
5 2 8:1 /external /home/data/mount rw - ext4 /dev/sda1 rw
",
        );
        let inside = |s: &str| contains_in(&table, Path::new("/home/data"), Path::new(s));
        assert!(inside("/short")?);
        assert!(inside("/short/not-created")?);
        assert!(inside("/external/nix")?);
        assert!(!inside("/other")?);
        assert!(!inside("/home/data-old")?);
        Ok(())
    }
}
