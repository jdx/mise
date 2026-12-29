use super::super::super::runtime::Runtime;
use super::super::{hold, keep, prefix_id};
use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    pins: PathBuf,
    now: SystemTime,
}

fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    Ok(fs::set_permissions(
        path,
        fs::Permissions::from_mode(0o700),
    )?)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes)?;
    Ok(fs::set_permissions(
        path,
        fs::Permissions::from_mode(0o600),
    )?)
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let (root, data) = (base.join("root"), base.join("data"));
        let pins = data.join("nix-local-pins");
        for dir in [&root, &data, &pins] {
            private_dir(dir)?;
        }
        fs::write(root.join(".mise-data"), data.as_os_str().as_encoded_bytes())?;
        drop(Runtime::open(&root, "output:test")?);
        private_dir(&root.join("runtime/local"))?;
        Ok(Self {
            _temp: temp,
            root,
            data,
            pins,
            now: SystemTime::now(),
        })
    }

    /// The directory of a finished build, as [generation::Entry] leaves it.
    fn finished(&self, key: u8) -> Result<PathBuf> {
        let key = hex::encode([key; 32]);
        let dir = self.root.join("runtime/local").join(&key);
        let id = "a".repeat(16);
        let store = dir.join(&id).join("store/pkg");
        fs::create_dir_all(&store)?;
        for dir in [&dir, &dir.join(&id)] {
            private_dir(dir)?;
        }
        fs::write(store.join("file"), "")?;
        // As in the store. It must not stop the removal.
        fs::set_permissions(&store, fs::Permissions::from_mode(0o555))?;
        fs::write(dir.join(&id).join("receipt"), "{}")?;
        let mut pin = id.into_bytes();
        pin.extend([0; 32]);
        write_private(&self.pins.join(&key), &pin)?;
        Ok(dir)
    }

    fn build(&self, key: u8, name: &str, source: &str, days_ago: u32) -> Result<PathBuf> {
        let dir = self.finished(key)?;
        Origin::new(Path::new("/project"), source, name)?.write(&dir)?;
        self.used(&dir, days_ago)?;
        Ok(dir)
    }

    fn used(&self, dir: &Path, days_ago: u32) -> Result<()> {
        let file = fs::File::options()
            .write(true)
            .open(dir.join("origin.json"))?;
        file.set_modified(self.now - DAY * days_ago)?;
        self.read(dir, days_ago)
    }

    /// The receipt was read, which all versions of mise do.
    fn read(&self, dir: &Path, days_ago: u32) -> Result<()> {
        let receipt = fs::File::open(dir.join("a".repeat(16)).join("receipt"))?;
        let times = fs::FileTimes::new().set_accessed(self.now - DAY * days_ago);
        Ok(receipt.set_times(times)?)
    }

    fn pin(&self, dir: &Path) -> PathBuf {
        self.pins.join(dir.file_name().unwrap())
    }

    fn collect(&self) -> Result<usize> {
        collect(&self.root, &self.data, self.now)
    }

    fn removing(&self) -> Result<usize> {
        let mut count = 0;
        for entry in fs::read_dir(self.root.join("runtime/builds"))? {
            let name = entry?.file_name();
            count += usize::from(name.to_string_lossy().starts_with(REMOVING));
        }
        Ok(count)
    }
}

#[test]
fn removes_a_build_that_another_replaced() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 9)?;
    let recent = fixture.build(2, "default", "two", 6)?;
    let last = fixture.build(3, "default", "three", 0)?;
    write_private(&fixture.pin(&old).with_extension("transform"), b"x")?;
    assert_eq!(fixture.collect()?, 1);
    assert!(!old.exists() && !fixture.pin(&old).exists());
    assert!(!fixture.pin(&old).with_extension("transform").exists());
    assert!(recent.exists() && fixture.pin(&recent).exists());
    assert!(last.exists() && fixture.pin(&last).exists());
    assert_eq!(fixture.removing()?, 0);
    assert_eq!(fixture.collect()?, 0);
    Ok(())
}

#[test]
fn keeps_the_last_build_of_everything() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut kept = vec![
        fixture.build(1, "default", "one", 400)?,
        fixture.build(2, "other", "two", 0)?,
        // Other inputs or approvals, but the same sources as the last one.
        fixture.build(3, "same", "one", 90)?,
        fixture.build(4, "same", "one", 80)?,
    ];
    // Of another project, or without a record.
    let elsewhere = fixture.finished(5)?;
    Origin::new(Path::new("/other"), "one", "other")?.write(&elsewhere)?;
    fixture.used(&elsewhere, 90)?;
    kept.extend([elsewhere, fixture.finished(6)?]);
    assert_eq!(fixture.collect()?, 0);
    assert!(kept.iter().all(|dir| dir.exists()));
    Ok(())
}

#[test]
fn a_build_that_did_not_finish_replaces_nothing() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 90)?;
    let unfinished = fixture.build(2, "default", "two", 0)?;
    fs::remove_file(fixture.pin(&unfinished))?;
    assert_eq!(fixture.collect()?, 0);
    assert!(old.exists() && unfinished.exists());
    Ok(())
}

#[test]
fn going_back_to_older_sources_keeps_their_build() -> Result<()> {
    let fixture = Fixture::new()?;
    let first = fixture.build(1, "default", "one", 90)?;
    let second = fixture.build(2, "default", "two", 60)?;
    fixture.used(&first, 0)?;
    assert_eq!(fixture.collect()?, 1);
    assert!(first.exists() && !second.exists());
    Ok(())
}

#[test]
fn a_use_by_an_older_mise_counts() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 30)?;
    let new = fixture.build(2, "default", "two", 20)?;
    fixture.read(&old, 1)?;
    // The older mise used the first one last, so that is the one to keep.
    assert_eq!(fixture.collect()?, 1);
    assert!(old.exists() && !new.exists());
    Ok(())
}

#[test]
fn a_time_in_the_future_neither_removes_nor_is_removed() -> Result<()> {
    let fixture = Fixture::new()?;
    let last = fixture.build(1, "default", "one", 30)?;
    let future = fixture.build(2, "default", "two", 0)?;
    let file = fs::File::options()
        .write(true)
        .open(future.join("origin.json"))?;
    file.set_modified(fixture.now + DAY * 400)?;
    assert_eq!(fixture.collect()?, 0);
    assert!(last.exists() && future.exists());
    // Its next use has the right time.
    fixture.used(&future, 0)?;
    assert_eq!(fixture.collect()?, 1);
    assert!(!last.exists() && future.exists());
    Ok(())
}

#[test]
fn does_nothing_during_a_build_or_a_command() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 90)?;
    fixture.build(2, "default", "two", 0)?;
    // A build and a layer hold the root.
    let held = hold(&fixture.root)?;
    assert_eq!(fixture.collect()?, 0);
    drop(held);
    // A command holds the runtime store.
    let runtime = Runtime::open(&fixture.root, "shell:test")?;
    assert!(fixture.collect().is_err());
    drop(runtime);
    // One whose mise was killed leaves only a marker.
    let marker = fixture.root.join("runtime/store/.mise-running-test");
    fs::write(&marker, "")?;
    assert!(fixture.collect().is_err());
    assert!(old.exists() && fixture.pin(&old).exists());
    fs::remove_file(marker)?;
    assert_eq!(fixture.collect()?, 1);
    Ok(())
}

#[test]
fn finishes_an_interrupted_cleanup() -> Result<()> {
    let fixture = Fixture::new()?;
    // Interrupted while deleting.
    let old = fixture.build(1, "default", "one", 90)?;
    let records = fixture.root.join("runtime/builds");
    private_dir(&records)?;
    fs::remove_file(fixture.pin(&old))?;
    fs::rename(&old, records.join(format!("{REMOVING}local-1-1")))?;
    // Interrupted between the pin and the build.
    let unpinned = fixture.build(2, "default", "two", 60)?;
    fs::remove_file(fixture.pin(&unpinned))?;
    let last = fixture.build(3, "default", "three", 0)?;
    // It may as well be a build that somebody is looking into, so not at once.
    assert_eq!(fixture.collect()?, 0);
    assert_eq!(fixture.removing()?, 0);
    assert!(unpinned.join("a".repeat(16)).exists());
    let later = fixture.now + DAY * 8;
    assert_eq!(collect(&fixture.root, &fixture.data, later)?, 1);
    assert!(!unpinned.join("a".repeat(16)).exists());
    assert!(last.exists() && fixture.pin(&last).exists());
    Ok(())
}

#[test]
fn an_out_link_keeps_the_build_too() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 90)?;
    fixture.build(2, "default", "two", 0)?;
    let cache = Runtime::open(&fixture.root, "output:test")?;
    let mut prefix = super::super::super::Prefix::new(&fixture.root, &cache.lease)?;
    prefix.retain("/nix/store/11111111111111111111111111111111-pkg")?;
    let output = prefix.path.clone();
    drop((prefix, cache));
    let link = fixture.data.join("result");
    keep(&output, Some(&link))?;
    symlink(output.join("r/pkg"), &link)?;
    let mut pin = prefix_id(&output).unwrap().as_bytes().to_vec();
    pin.extend([0; 32]);
    write_private(&fixture.pin(&old).with_extension("build"), &pin)?;
    assert_eq!(fixture.collect()?, 0);
    fs::remove_file(&link)?;
    assert_eq!(fixture.collect()?, 1);
    // The output is a copy with a cleanup of its own.
    assert!(!old.exists() && output.exists());
    Ok(())
}

#[test]
fn leaves_the_root_of_another_installation_alone() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 90)?;
    fixture.build(2, "default", "two", 0)?;
    fs::write(fixture.root.join(".mise-data"), "/elsewhere")?;
    assert!(fixture.collect().is_err());
    assert!(old.exists());
    Ok(())
}

#[test]
fn removes_a_batch_at_a_time() -> Result<()> {
    let fixture = Fixture::new()?;
    for key in 0..=BATCH as u8 {
        fixture.build(key, "default", &key.to_string(), 90)?;
    }
    fixture.build(100, "default", "last", 0)?;
    assert_eq!(fixture.collect()?, BATCH);
    assert_eq!(fixture.collect()?, 1);
    assert_eq!(fixture.collect()?, 0);
    Ok(())
}
