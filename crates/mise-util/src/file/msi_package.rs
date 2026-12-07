//! Unpacks Windows Installer packages (`.msi`) the way an administrative
//! install (`msiexec /a`) lays them out, without running Windows Installer.
//!
//! A package is a database whose File, Component and Directory tables say
//! where each file goes, plus the cabinets that hold the files. Only what a
//! portable tool needs is read: registry entries, shortcuts, services and
//! custom actions are skipped.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Read};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use eyre::{Context, Result, bail, eyre};

use super::cab::Cabinet;
use super::{ExtractOptions, display_path, extract_limit, extract_limit_error, is_plain_file_name};
use crate::path::{Path, PathBuf};

/// Summary information word count bit: the package names files by their
/// short (8.3) names.
const WORD_COUNT_SHORT_NAMES: i32 = 0x1;
/// Summary information word count bit: files are compressed in cabinets unless
/// a file's attributes say otherwise.
const WORD_COUNT_COMPRESSED: i32 = 0x2;
const FILE_ATTR_NONCOMPRESSED: i32 = 0x2000;
const FILE_ATTR_COMPRESSED: i32 = 0x4000;
/// More threads than this rarely help: writing the files is what takes the time.
const MAX_THREADS: usize = 8;

/// A file of the package and where it goes.
struct PackageFile {
    /// The key of its row in the File table, which names it in the cabinet.
    key: String,
    /// Where it goes, relative to the directory the package is unpacked to.
    path: Vec<String>,
    sequence: i32,
}

/// Where the package's files go and which cabinets hold them.
struct Layout {
    files: Vec<PackageFile>,
    /// Names of the cabinets embedded in the package as streams.
    cabinets: Vec<String>,
}

/// The value of `column` in `row` as a string, or `None` if it is null.
fn string(row: &msi::Row, column: &str) -> Option<String> {
    row[column].as_str().map(str::to_string)
}

fn select(
    package: &mut msi::Package<File>,
    table: &str,
    columns: &[&str],
) -> Result<Vec<msi::Row>> {
    let Some(t) = package.get_table(table) else {
        bail!("msi package has no {table} table");
    };
    if let Some(column) = columns.iter().find(|c| !t.has_column(c)) {
        bail!("msi package's {table} table has no {column} column");
    }
    Ok(package
        .select_rows(msi::Select::table(table))
        .wrap_err_with(|| format!("failed to read the {table} table"))?
        .collect())
}

/// One of the names a `short|long` value holds.
fn pick_name(value: &str, short_names: bool) -> &str {
    match value.split_once('|') {
        Some((_, long)) if !short_names && !long.is_empty() => long,
        Some((short, _)) => short,
        None => value,
    }
}

/// The name a directory has in an administrative image, which is the source
/// part of its `DefaultDir` (`target:source`, or one name for both). `None`
/// for `.`, a directory that is its parent.
fn source_dir_name(default_dir: &str, short_names: bool) -> Option<&str> {
    let source = default_dir
        .split_once(':')
        .map_or(default_dir, |(_, source)| source);
    Some(pick_name(source, short_names)).filter(|name| *name != ".")
}

/// `name` if it is one plain path component that Windows keeps as it is. A `:`
/// is refused: on Windows, `name:stream` writes an alternate data stream of
/// `name`. So is a trailing `.` or space, which Windows drops, making
/// `tool.exe.` the same file as `tool.exe`.
/// Whether Windows takes `name` for a device in every directory, whatever its
/// extension: `nul.txt` writes to the null device, not to a file.
fn is_windows_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1"
                        | "2"
                        | "3"
                        | "4"
                        | "5"
                        | "6"
                        | "7"
                        | "8"
                        | "9"
                        | "\u{b9}"
                        | "\u{b2}"
                        | "\u{b3}"
                )
            })
        }),
    }
}

fn checked_name(name: &str) -> Result<String> {
    if !is_plain_file_name(name)
        || matches!(name, "." | "..")
        || name.contains([':', '\0'])
        || name.ends_with(['.', ' '])
        || is_windows_device_name(name)
    {
        bail!("msi package has an unsafe file or directory name: {name:?}");
    }
    Ok(name.to_string())
}

fn read_layout(package: &mut msi::Package<File>) -> Result<Layout> {
    let word_count = package.summary_info().word_count().unwrap_or(0);
    let short_names = word_count & WORD_COUNT_SHORT_NAMES != 0;
    let compressed_by_default = word_count & WORD_COUNT_COMPRESSED != 0;

    let mut directories = HashMap::new();
    for row in select(
        package,
        "Directory",
        &["Directory", "Directory_Parent", "DefaultDir"],
    )? {
        let (Some(id), Some(default_dir)) = (string(&row, "Directory"), string(&row, "DefaultDir"))
        else {
            continue;
        };
        let parent = string(&row, "Directory_Parent").filter(|parent| *parent != id);
        directories.insert(id, (parent, default_dir));
    }
    let mut dir_paths: HashMap<String, Vec<String>> = HashMap::new();
    let mut dir_path = |id: &str| -> Result<Vec<String>> {
        if let Some(path) = dir_paths.get(id) {
            return Ok(path.clone());
        }
        // Walk up to the root, which is where the package is unpacked to.
        let mut names = vec![];
        let mut current = Some(id.to_string());
        let mut seen = HashSet::new();
        while let Some(dir) = current {
            if !seen.insert(dir.clone()) {
                bail!("msi package's Directory table has a cycle at {dir}");
            }
            let Some((parent, default_dir)) = directories.get(&dir) else {
                bail!("msi package has no directory {dir}");
            };
            if parent.is_some()
                && let Some(name) = source_dir_name(default_dir, short_names)
            {
                names.push(checked_name(name)?);
            }
            current = parent.clone();
        }
        names.reverse();
        dir_paths.insert(id.to_string(), names.clone());
        Ok(names)
    };

    let mut component_dirs = HashMap::new();
    for row in select(package, "Component", &["Component", "Directory_"])? {
        if let (Some(component), Some(dir)) =
            (string(&row, "Component"), string(&row, "Directory_"))
        {
            component_dirs.insert(component, dir);
        }
    }

    let mut files = vec![];
    let file_columns = ["File", "Component_", "FileName", "Attributes", "Sequence"];
    for row in select(package, "File", &file_columns)? {
        let (Some(key), Some(component), Some(file_name)) = (
            string(&row, "File"),
            string(&row, "Component_"),
            string(&row, "FileName"),
        ) else {
            continue;
        };
        let Some(dir) = component_dirs.get(&component) else {
            bail!("msi package has no component {component} for file {key}");
        };
        let mut path = dir_path(dir)?;
        path.push(checked_name(pick_name(&file_name, short_names))?);
        let attributes = row["Attributes"].as_int().unwrap_or(0);
        let compressed = if attributes & FILE_ATTR_COMPRESSED != 0 {
            true
        } else if attributes & FILE_ATTR_NONCOMPRESSED != 0 {
            false
        } else {
            compressed_by_default
        };
        if !compressed {
            bail!(
                "msi package keeps {} next to the package rather than inside it, which is not supported",
                path.join("/")
            );
        }
        files.push(PackageFile {
            key,
            path,
            sequence: row["Sequence"].as_int().unwrap_or(0),
        });
    }

    let mut cabinets = vec![];
    for row in select(package, "Media", &["Cabinet"])? {
        match string(&row, "Cabinet") {
            // Each cabinet is read once, however many rows name it, so the
            // cabinets held in memory are never more than the package's size.
            Some(cabinet) if cabinet.starts_with('#') => {
                let name = cabinet[1..].to_string();
                if !cabinets.contains(&name) {
                    cabinets.push(name);
                }
            }
            Some(cabinet) if !cabinet.is_empty() => bail!(
                "msi package keeps its files in {cabinet}, a cabinet outside the package, which is not supported"
            ),
            _ => {}
        }
    }
    Ok(Layout { files, cabinets })
}

/// `path` with each character mapped the way Windows compares names: one
/// character for one, as NTFS's upcase table does, so no character is folded
/// into a sequence, as `to_lowercase` folds `İ` into `i` and a dot.
///
/// A character becomes its upper case. Where that is several characters, as
/// for `ß` or the Greek `ᾀ` (whose upper case is `ἈΙ`), it becomes its
/// lower case instead if that is one character, which puts `ᾀ` and its title
/// case `ᾈ` together as NTFS does, and otherwise stays as it is.
pub(super) fn windows_path_key(path: &str) -> String {
    fn single(mut chars: impl Iterator<Item = char>) -> Option<char> {
        match (chars.next(), chars.next()) {
            (Some(c), None) => Some(c),
            _ => None,
        }
    }
    path.chars()
        .map(|c| {
            single(c.to_uppercase())
                .or_else(|| single(c.to_lowercase()))
                .unwrap_or(c)
        })
        .collect()
}

fn open_package(archive: &Path) -> Result<msi::Package<File>> {
    msi::open(archive)
        .wrap_err_with(|| format!("failed to open msi package: {}", display_path(archive)))
}

/// The top-level entries of what [`unmsi`] would unpack, and whether each is a
/// directory, as far as it takes to tell whether there is more than one.
pub(super) fn inspect_msi_contents(archive: &Path) -> Result<Vec<(String, bool)>> {
    let layout = read_layout(&mut open_package(archive)?)?;
    let mut top_level = BTreeMap::new();
    for file in &layout.files {
        let is_dir = top_level.entry(file.path[0].clone()).or_insert(false);
        *is_dir |= file.path.len() > 1;
        if top_level.len() > 1 {
            break;
        }
    }
    Ok(top_level.into_iter().collect())
}

/// A file to write, and where its data is in its folder.
struct Job {
    dest: PathBuf,
    offset: u64,
    size: u64,
    mtime: Option<std::time::SystemTime>,
}

/// The files of one folder of one cabinet, by offset.
struct FolderJobs {
    cabinet: usize,
    folder: u16,
    jobs: Vec<Job>,
}

/// The time a cabinet records for a file: MS-DOS date and time fields, read as
/// UTC so that the same package unpacks the same everywhere.
fn dos_time(date: u16, time: u16) -> Option<std::time::SystemTime> {
    let datetime = jiff::civil::DateTime::new(
        1980 + (date >> 9) as i16,
        ((date >> 5) & 0xf) as i8,
        (date & 0x1f) as i8,
        (time >> 11) as i8,
        ((time >> 5) & 0x3f) as i8,
        ((time & 0x1f) * 2) as i8,
        0,
    )
    .ok()?;
    let seconds = jiff::tz::TimeZone::UTC
        .to_timestamp(datetime)
        .ok()?
        .as_second();
    // MS-DOS dates start in 1980, so this is never before the epoch.
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds.try_into().ok()?))
}

pub(super) fn unmsi(archive: &Path, dest: &Path, opts: &ExtractOptions<'_>) -> Result<()> {
    debug!("unmsi {} -d {}", archive.display(), dest.display());
    if let Some(pr) = &opts.pr {
        pr.set_message(format!(
            "extract {}",
            archive.file_name().unwrap().to_string_lossy()
        ));
    }
    super::run_blocking(|| {
        unmsi_inner(archive, dest, opts)
            .wrap_err_with(|| format!("failed to extract msi package: {}", display_path(archive)))
    })
}

fn unmsi_inner(archive: &Path, dest: &Path, opts: &ExtractOptions<'_>) -> Result<()> {
    let mut package = open_package(archive)?;
    let layout = read_layout(&mut package)?;

    // Where each file goes once `strip_components` leading directories are
    // dropped. When two files land on the same path, the one installed last
    // wins, as it would in an install. Paths that differ only in case are the
    // same path, as they are on Windows, so that two threads never write one
    // file.
    let mut targets: HashMap<&str, PathBuf> = HashMap::new();
    let mut by_path: HashMap<String, (PathBuf, &PackageFile)> = HashMap::new();
    for file in &layout.files {
        if file.path.len() <= opts.strip_components {
            continue;
        }
        let rel = &file.path[opts.strip_components..];
        let key = windows_path_key(&rel.join("/"));
        match by_path.get(&key) {
            Some((_, other)) if other.sequence > file.sequence => {}
            _ => {
                by_path.insert(key, (rel.iter().collect(), file));
            }
        }
    }
    for (rel, file) in by_path.into_values() {
        targets.insert(&file.key, dest.join(rel));
    }

    let mut cabinets = vec![];
    for name in &layout.cabinets {
        let mut data = vec![];
        package
            .read_stream(name)
            .wrap_err_with(|| format!("msi package has no cabinet {name}"))?
            .read_to_end(&mut data)?;
        let cabinet =
            Cabinet::parse(&data).wrap_err_with(|| format!("failed to read cabinet {name}"))?;
        cabinets.push((data, cabinet));
    }

    let mut found = HashSet::new();
    let mut folders: BTreeMap<(usize, u16), Vec<Job>> = BTreeMap::new();
    let mut declared = 0u64;
    let limit = extract_limit(archive)?;
    for (index, (_, cabinet)) in cabinets.iter().enumerate() {
        for file in &cabinet.files {
            let Some(dest) = targets.get(file.name.as_str()) else {
                continue;
            };
            if !found.insert(file.name.as_str()) {
                continue;
            }
            declared = declared.saturating_add(file.size);
            if declared > limit {
                return Err(extract_limit_error(limit).into());
            }
            folders.entry((index, file.folder)).or_default().push(Job {
                dest: dest.clone(),
                offset: file.offset,
                size: file.size,
                mtime: opts
                    .preserve_mtime
                    .then(|| dos_time(file.date, file.time))
                    .flatten(),
            });
        }
    }
    if let Some(missing) = layout
        .files
        .iter()
        .find(|f| targets.contains_key(f.key.as_str()) && !found.contains(f.key.as_str()))
    {
        bail!(
            "msi package has no cabinet that holds {}",
            missing.path.join("/")
        );
    }

    let mut dirs: Vec<&Path> = targets.values().filter_map(|p| p.parent()).collect();
    dirs.sort();
    dirs.dedup();
    super::create_dir_all(dest)?;
    for dir in dirs {
        super::create_dir_all(dir)?;
    }

    let mut work: Vec<FolderJobs> = folders
        .into_iter()
        .map(|((cabinet, folder), mut jobs)| {
            jobs.sort_by_key(|job| (job.offset, job.size));
            FolderJobs {
                cabinet,
                folder,
                jobs,
            }
        })
        .collect();
    // The biggest folders first, so that one does not start last and keep a
    // single thread busy after the others are done.
    work.sort_by_key(|w| std::cmp::Reverse(w.jobs.iter().map(|j| j.size).sum::<u64>()));

    // Decoding is held to the same budget as writing: in a well-formed package
    // every decoded byte belongs to a file.
    let budget = AtomicU64::new(limit);
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let first_error = Mutex::new(None);
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_THREADS)
        .min(work.len());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while !failed.load(Ordering::Relaxed) {
                    let Some(folder) = work.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };
                    let (data, cabinet) = &cabinets[folder.cabinet];
                    if let Err(err) = extract_folder(cabinet, data, folder, &budget, limit) {
                        failed.store(true, Ordering::Relaxed);
                        first_error.lock().unwrap().get_or_insert(err);
                    }
                }
            });
        }
    });
    if let Some(err) = first_error.into_inner().unwrap() {
        return Err(err);
    }
    Ok(())
}

fn extract_folder(
    cabinet: &Cabinet,
    data: &[u8],
    folder: &FolderJobs,
    budget: &AtomicU64,
    limit: u64,
) -> Result<()> {
    let mut reader = cabinet.folder_reader(data, folder.folder, budget, limit);
    for job in &folder.jobs {
        let err = || format!("failed to extract {}", display_path(&job.dest));
        let file = File::create(&job.dest).wrap_err_with(err)?;
        let mut out = BufWriter::new(file);
        reader
            .copy_range(job.offset, job.size, &mut out)
            .wrap_err_with(err)?;
        let file = out
            .into_inner()
            .map_err(|e| eyre!(e.into_error()))
            .wrap_err_with(err)?;
        if let Some(mtime) = job.mtime {
            file.set_modified(mtime).wrap_err_with(err)?;
        }
    }
    Ok(())
}
