//! A bounded sequence of regular files. Materialize only into a fresh private
//! directory. No tar extensions, symlinks, hard links or device nodes.
use super::{ask, confirm, review};
use jdx_err::{Result, bail, err};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

pub(super) const LIMIT: usize = 64 * 1024 * 1024;
const FILES: usize = 10_000;
const DIRECTORIES: usize = 10_000;
const SKIP: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    "**/.config/gcloud",
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "id_*",
    ".netrc",
    ".npmrc",
    ".git-credentials",
    ".mise.local.toml",
    "mise.local.toml",
];

fn validate(path: &str) -> Result<()> {
    if path.len() > 4096
        || path.contains('\\')
        || !review::printable_chars(path).eq(path.chars())
        || path
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || part.eq_ignore_ascii_case(".git"))
    {
        bail!("invalid snapshot path");
    }
    Ok(())
}

pub(super) fn digest(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn exclusion_globs(excludes: &[impl AsRef<str>]) -> Result<globset::GlobSet> {
    let mut patterns = globset::GlobSetBuilder::new();
    for pat in excludes {
        patterns.add(
            globset::GlobBuilder::new(pat.as_ref())
                .case_insensitive(true)
                .build()?,
        );
    }
    Ok(patterns.build()?)
}

pub(super) async fn build(extra: &[String], deadline: std::time::Instant) -> Result<Vec<u8>> {
    let input = ask("Directory to send [current directory]", deadline).await?;
    let dir = fs::canonicalize(if input.is_empty() { "." } else { &input })?;
    let mut excludes = extra.to_vec();
    excludes.extend(SKIP.iter().map(|p| p.to_string()));
    let host = crate::system::remote::ad_hoc_host("setup", dir.clone(), &excludes)?;
    host.check_source()?;
    let globs = exclusion_globs(&host.exclude)?;
    let mut data = vec![];
    let mut count = 0;
    safe_eprintln!(
        "Working tree including uncommitted and untracked files in {}",
        review::printable(&dir.display().to_string())
    );
    for entry in walkdir::WalkDir::new(&dir)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            !globs.is_match(e.file_name())
                && !globs.is_match(e.path().strip_prefix(&dir).unwrap_or(e.path()))
        })
    {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        let path = entry
            .path()
            .strip_prefix(&dir)?
            .to_str()
            .ok_or_else(|| err!("non-UTF-8 path"))?;
        validate(path)?;
        if !entry.file_type().is_file() {
            bail!("exclude the link or special file {path} with --exclude");
        }
        count += 1;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(entry.path())?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || count > FILES
            || meta.len() > LIMIT as u64
            || data.len() + 7 + path.len() + meta.len() as usize > LIMIT
        {
            bail!("snapshot exceeds 64 MiB or {FILES} regular files");
        }
        data.extend_from_slice(&(path.len() as u16).to_be_bytes());
        data.extend_from_slice(path.as_bytes());
        data.push(u8::from(meta.permissions().mode() & 0o111 != 0));
        data.extend_from_slice(&(meta.len() as u32).to_be_bytes());
        if file.take(meta.len()).read_to_end(&mut data)? as u64 != meta.len() {
            bail!("{path} changed during snapshot");
        }
        safe_eprintln!("  {path} ({} bytes)", meta.len());
    }
    if count == 0 {
        bail!("empty snapshot");
    }
    // Check the same directory budget before asking to send the snapshot.
    parse(&data)?;
    safe_eprintln!("Snapshot SHA-256    {}", digest(&data));
    confirm(
        "Send exactly these files? Check for secrets before allowing.",
        deadline,
    )
    .await?;
    Ok(data)
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    input
        .split_off(..len)
        .ok_or_else(|| err!("truncated snapshot"))
}

struct Entry<'a> {
    path: &'a str,
    mode: u32,
    bytes: &'a [u8],
}

// Validate the entire tree before writing anything. File and byte limits
// alone allow millions of distinct directories in a single snapshot.
fn parse(mut data: &[u8]) -> Result<Vec<Entry<'_>>> {
    if data.is_empty() || data.len() > LIMIT {
        bail!("invalid snapshot size");
    }
    let mut entries = Vec::new();
    let mut directories = HashSet::new();
    while !data.is_empty() {
        if entries.len() == FILES {
            bail!("too many snapshot files");
        }
        let n = u16::from_be_bytes(take(&mut data, 2)?.try_into()?);
        let path = std::str::from_utf8(take(&mut data, n.into())?)?;
        validate(path)?;
        let mode = match take(&mut data, 1)?[0] {
            0 => 0o600,
            1 => 0o700,
            _ => bail!("invalid snapshot permissions"),
        };
        let size = u32::from_be_bytes(take(&mut data, 4)?.try_into()?);
        let bytes = take(&mut data, size as usize)?;
        let mut current = path;
        while let Some((parent, _)) = current.rsplit_once('/') {
            // Every previously seen directory already includes its ancestors.
            if !directories.insert(parent) {
                break;
            }
            if directories.len() > DIRECTORIES {
                bail!("snapshot exceeds {DIRECTORIES} directories");
            }
            current = parent;
        }
        entries.push(Entry { path, mode, bytes });
    }
    Ok(entries)
}

pub(super) fn extract(data: &[u8], dir: &Path) -> Result<()> {
    for Entry { path, mode, bytes } in parse(data)? {
        let file = dir.join(path);
        fs::create_dir_all(file.parent().ok_or_else(|| err!("invalid path"))?)?;
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .open(file)?
            .write_all(bytes)?;
        safe_eprintln!("  {path} ({} bytes)", bytes.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prune_gcloud_directories_at_any_depth() -> Result<()> {
        let globs = exclusion_globs(SKIP)?;
        assert!(globs.is_match(".config/gcloud"));
        assert!(globs.is_match("user/home/.config/gcloud"));
        assert!(globs.is_match("dotfiles/.Config/GCloud"));
        assert!(!globs.is_match("user/home/.config/gcloud-tools"));
        Ok(())
    }

    #[test]
    fn directory_budget_counts_unique_parents_before_writing() -> Result<()> {
        fn append(data: &mut Vec<u8>, path: &str) {
            data.extend_from_slice(&(path.len() as u16).to_be_bytes());
            data.extend_from_slice(path.as_bytes());
            data.extend_from_slice(&[0; 5]);
        }

        let dir = tempfile::tempdir()?;
        let mut data = Vec::new();
        for i in 0..DIRECTORIES / 2 {
            append(&mut data, &format!("{i}/sub/file"));
        }
        append(&mut data, "0/sub/another");
        assert!(parse(&data).is_ok());
        append(&mut data, "0/extra/file");
        let error = extract(&data, dir.path()).unwrap_err();
        assert!(error.to_string().contains("directories"));
        assert!(fs::read_dir(dir.path())?.next().is_none());
        Ok(())
    }

    #[test]
    fn only_new_regular_files_inside_the_project() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let prefix = "dir/".repeat(70);
        validate(&format!("{prefix}file"))?;
        assert!(validate(&format!("{prefix}bad\nname")).is_err());
        for bad in [
            "../bad",
            "/bad",
            "a//bad",
            "a/./bad",
            ".GIT/config",
            "a\\bad",
            "a\nbad",
            "",
        ] {
            assert!(validate(bad).is_err());
        }
        let file = b"\0\x03a/b\x01\0\0\0\x02hi";
        extract(file, dir.path())?;
        assert_eq!(fs::read(dir.path().join("a/b"))?, b"hi");
        assert!(extract(file, dir.path()).is_err());
        assert!(extract(&file[..9], dir.path()).is_err());
        Ok(())
    }
}
