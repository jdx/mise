use super::super::super::runtime::Runtime;
use super::super::{BATCH, hold, keep, prefix_id};
use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    pins: PathBuf,
    projects: PathBuf,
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

/// Read-only folders with files, as in the store, would stay.
impl Drop for Fixture {
    fn drop(&mut self) {
        let dirs = walkdir::WalkDir::new(self._temp.path()).into_iter();
        for dir in dirs.flatten().filter(|entry| entry.file_type().is_dir()) {
            let _ = fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700));
        }
    }
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let (root, data) = (base.join("root"), base.join("data"));
        let pins = data.join("nix-local-pins");
        let projects = base.join("projects");
        fs::create_dir_all(projects.join("default"))?;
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
            projects,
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
        self.build_in("default", key, name, source, days_ago)
    }

    fn build_in(
        &self,
        project: &str,
        key: u8,
        name: &str,
        source: &str,
        days_ago: u32,
    ) -> Result<PathBuf> {
        let dir = self.finished(key)?;
        let project = self.projects.join(project);
        Origin::new((&project, b""), source, name, "package")?.write(&dir)?;
        self.used(&dir, days_ago)?;
        Ok(dir)
    }

    fn used(&self, dir: &Path, days_ago: u32) -> Result<()> {
        let file = fs::File::options()
            .write(true)
            .open(dir.join(".origin.json"))?;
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
        self.collect_using(None)
    }

    fn collect_using(&self, source: Option<&str>) -> Result<usize> {
        let place = (&*self.root, &*self.data);
        collect(place, self.now, source, Pass::Automatic)
    }

    /// Another copy of the output that `build` made, with an `--out-link`.
    fn output(&self, build: &Path, link: &Path) -> Result<PathBuf> {
        const LOGICAL: &str = "/nix/store/11111111111111111111111111111111-pkg";
        let time = build.join(".origin.json").metadata()?.modified()?;
        let (origin, _) = Origin::read(build)?.unwrap();
        origin.with_output(LOGICAL.into()).write(build)?;
        let file = fs::File::options()
            .write(true)
            .open(build.join(".origin.json"))?;
        file.set_modified(time)?;
        let cache = Runtime::open(&self.root, "output:test")?;
        let mut prefix = super::super::super::Prefix::new(&self.root, &cache.lease)?;
        prefix.retain(LOGICAL)?;
        let output = prefix.path.clone();
        keep(&output, Some(link))?;
        let _ = fs::remove_file(link);
        symlink(output.join("r/pkg"), link)?;
        let mut pin = prefix_id(&output).unwrap().as_bytes().to_vec();
        pin.extend([0; 32]);
        write_private(&self.pin(build).with_extension("build"), &pin)?;
        Ok(output)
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
    fs::create_dir(fixture.projects.join("second"))?;
    let elsewhere = fixture.build_in("second", 5, "other", "one", 90)?;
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
        .open(future.join(".origin.json"))?;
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
    assert_eq!(
        collect((&fixture.root, &fixture.data), later, None, Pass::Automatic)?,
        1
    );
    assert!(!unpinned.join("a".repeat(16)).exists());
    assert!(last.exists() && fixture.pin(&last).exists());
    Ok(())
}

#[test]
fn an_out_link_keeps_the_build_too() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 90)?;
    fixture.build(2, "default", "two", 0)?;
    let link = fixture.data.join("result");
    let output = fixture.output(&old, &link)?;
    assert_eq!(fixture.collect()?, 0);
    // Another version of mise relocated the output again, and the link stayed.
    let newer = fixture.output(&old, &fixture.data.join("other"))?;
    fs::remove_file(fixture.data.join("other"))?;
    assert_eq!(fixture.collect()?, 0);
    // Also once that copy and what names it are gone.
    fs::remove_dir_all(&newer)?;
    fs::remove_file(fixture.pin(&old).with_extension("build"))?;
    assert_eq!(fixture.collect()?, 0);
    fs::remove_file(&link)?;
    assert_eq!(fixture.collect()?, 1);
    // The output is a copy with a cleanup of its own.
    assert!(!old.exists() && output.exists());
    Ok(())
}

#[test]
fn an_unreadable_record_keeps_only_the_builds_of_its_output() -> Result<()> {
    let fixture = Fixture::new()?;
    let linked = fixture.build(1, "one", "old", 90)?;
    fixture.build(2, "one", "new", 0)?;
    let other = fixture.build(3, "two", "old", 90)?;
    fixture.build(4, "two", "new", 0)?;
    let output = fixture.output(&linked, &fixture.data.join("result"))?;
    // Nothing but the record leads from the output to the build.
    fs::remove_file(fixture.pin(&linked).with_extension("build"))?;
    let record = fixture.root.join("runtime/builds");
    let record = record.join(prefix_id(&output).unwrap());
    fs::remove_file(&record)?;
    fs::create_dir(&record)?;
    let err = fixture.collect().unwrap_err().to_string();
    assert!(err.contains(record.to_str().unwrap()), "{err}");
    assert!(linked.exists() && !other.exists());
    Ok(())
}

#[test]
fn a_damaged_record_keeps_the_builds_of_its_output() -> Result<()> {
    let fixture = Fixture::new()?;
    let linked = fixture.build(1, "one", "old", 90)?;
    fixture.build(2, "one", "new", 0)?;
    let other = fixture.build(3, "two", "old", 90)?;
    fixture.build(4, "two", "new", 0)?;
    let output = fixture.output(&linked, &fixture.data.join("result"))?;
    // Nothing but the record leads from this output to the build, as if it had one of its own.
    fs::remove_file(fixture.pin(&linked).with_extension("build"))?;
    let record = fixture.root.join("runtime/builds");
    let record = record.join(prefix_id(&output).unwrap());
    fs::write(&record, "{")?;
    let err = fixture.collect().unwrap_err().to_string();
    assert!(err.contains(record.to_str().unwrap()), "{err}");
    assert!(linked.exists() && !other.exists());
    Ok(())
}

#[test]
fn an_entry_that_cannot_be_listed_keeps_only_what_it_may_need() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "one", "old", 90)?;
    fixture.build(2, "one", "new", 60)?;
    let unpinned = fixture.build(3, "two", "old", 90)?;
    fs::remove_file(fixture.pin(&unpinned))?;
    fs::File::open(unpinned.join("a".repeat(16)))?.set_modified(fixture.now - DAY * 90)?;
    let records = fixture.root.join("runtime/builds");
    private_dir(&records)?;
    // It could be the record of an output that a link needs.
    let entry = records.join("unlistable");
    fs::write(&entry, "")?;
    let err = fixture.collect().unwrap_err().to_string();
    assert!(err.contains(records.to_str().unwrap()), "{err}");
    assert!(old.exists() && !unpinned.join("a".repeat(16)).exists());
    fs::remove_file(entry)?;
    // It could be the build that was used last, of the same sources as the old one.
    fs::create_dir(fixture.projects.join("gone"))?;
    let gone = fixture.build_in("gone", 4, "one", "old", 90)?;
    fs::remove_dir(fixture.projects.join("gone"))?;
    let local = fixture.root.join("runtime/local");
    let entry = local.join("unlistable");
    fs::write(&entry, "")?;
    let err = fixture.collect().unwrap_err().to_string();
    assert!(err.contains(local.to_str().unwrap()), "{err}");
    assert!(old.exists() && !gone.exists());
    fs::remove_file(entry)?;
    let last = fixture.build(5, "one", "old", 30)?;
    fixture.collect()?;
    assert!(old.exists());
    // Now the one from other sources is the last. The cleanup has just removed that.
    fixture.used(&last, 80)?;
    fixture.build(2, "one", "new", 60)?;
    fixture.collect()?;
    assert!(!old.exists() && !last.exists());
    Ok(())
}

#[test]
fn a_build_that_cannot_be_read_counts_as_the_last() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "one", "old", 90)?;
    let new = fixture.build(2, "one", "new", 60)?;
    let last = fixture.build(3, "one", "old", 30)?;
    let (pin, origin) = (fixture.pin(&last), last.join(Origin::FILE));
    let build = last.join("a".repeat(16));
    // One that isn't used for long either, whose pin says that it isn't a leftover.
    fs::File::open(&build)?.set_modified(fixture.now - DAY * 30)?;
    let check = |path: &Path| {
        let err = fixture.collect().unwrap_err().to_string();
        assert!(err.contains(path.to_str().unwrap()), "{err}");
        assert!(old.exists() && new.exists() && build.exists());
    };
    for path in [&pin, &origin] {
        let bytes = fs::read(path)?;
        let used = path.metadata()?.modified()?;
        write_private(path, b"damaged")?;
        check(path);
        write_private(path, &bytes)?;
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(used)?;
    }
    let mode = |path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
    mode(&last, 0o755)?;
    check(&last);
    mode(&last, 0o700)?;
    if !nix::unistd::geteuid().is_root() {
        mode(&build, 0o000)?;
        check(&build.join("receipt"));
        mode(&build, 0o700)?;
    }
    // mise 2026.12.21 and older made none, so this one isn't damaged.
    fs::remove_file(origin)?;
    assert_eq!(fixture.collect()?, 1);
    assert!(!old.exists() && new.exists() && build.exists());
    Ok(())
}

#[test]
fn an_output_of_an_unknown_build_keeps_only_the_finished_builds() -> Result<()> {
    let fixture = Fixture::new()?;
    let linked = fixture.build(1, "one", "old", 90)?;
    fixture.build(2, "one", "new", 0)?;
    let output = fixture.output(&linked, &fixture.data.join("result"))?;
    let unpinned = fixture.build(3, "two", "old", 90)?;
    fs::remove_file(fixture.pin(&unpinned))?;
    let unpinned = unpinned.join("a".repeat(16));
    fs::File::open(&unpinned)?.set_modified(fixture.now - DAY * 90)?;
    let record = fixture.root.join("runtime/builds");
    let record = record.join(prefix_id(&output).unwrap());
    for path in [&record, &output.join(super::super::MARKER)] {
        fs::remove_file(path)?;
        fs::create_dir(path)?;
    }
    let err = fixture.collect().unwrap_err().to_string();
    for path in [&record, &output] {
        assert!(err.contains(&format!("{}: ", path.display())), "{err}");
    }
    assert!(linked.exists() && !unpinned.exists());
    // Following the message helps.
    fs::remove_dir_all(&output)?;
    fs::remove_dir(&record)?;
    // Also the folder that the other one was in.
    assert_eq!(fixture.collect()?, 2);
    assert!(!linked.exists() && !unpinned.parent().unwrap().exists());
    Ok(())
}

#[test]
fn leftovers_that_cannot_be_deleted_do_not_fill_the_batch() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 90)?;
    fixture.build(2, "default", "two", 0)?;
    for n in 0..BATCH {
        let bad = fixture.root.join(format!("runtime/builds/{REMOVING}{n}"));
        fs::create_dir_all(bad.join("undeletable"))?;
    }
    private_dir(&fixture.root.join("runtime/builds"))?;
    assert!(fixture.collect().is_err());
    assert!(!old.exists());
    assert_eq!(fixture.removing()?, BATCH);
    Ok(())
}

#[test]
fn what_an_interrupted_removal_left_of_a_build_goes() -> Result<()> {
    let fixture = Fixture::new()?;
    let bare = |key, days_ago| -> Result<PathBuf> {
        let dir = fixture.build(key, "default", &key.to_string(), days_ago)?;
        fs::remove_file(fixture.pin(&dir))?;
        crate::file::remove_all(dir.join("a".repeat(16)))?;
        Ok(dir)
    };
    // Its folder may be one that a build was making just now.
    let new = bare(1, 6)?;
    let old = bare(2, 8)?;
    // More than the record is left, or something still names the build.
    let more = bare(3, 8)?;
    fs::write(more.join("file"), "")?;
    let named = bare(4, 8)?;
    write_private(&fixture.pin(&named).with_extension("build"), b"id")?;
    let held = hold(&fixture.root)?;
    assert_eq!(fixture.collect()?, 0);
    assert!(old.exists());
    drop(held);
    assert_eq!(fixture.collect()?, 1);
    assert!(!old.exists());
    assert!(new.exists() && more.exists() && named.exists());
    let place = (&*fixture.root, &*fixture.data);
    let pass = Pass::OnDemand {
        dry_run: false,
        now: true,
    };
    assert_eq!(collect(place, fixture.now, None, pass)?, 1);
    assert!(!new.exists() && more.exists() && named.exists());
    Ok(())
}

#[test]
fn an_out_link_keeps_one_of_several_builds_with_the_same_output() -> Result<()> {
    let fixture = Fixture::new()?;
    let link = fixture.data.join("result");
    let mut builds = Vec::new();
    // Edits of a file that the package doesn't use.
    for (key, days_ago) in [(1, 90), (2, 60), (3, 30)] {
        let build = fixture.build(key, "default", &key.to_string(), days_ago)?;
        fixture.output(&build, &link)?;
        builds.push(build);
    }
    fixture.build(4, "default", "last", 0)?;
    assert_eq!(fixture.collect()?, 2);
    assert!(builds[2].exists());
    // Also of two with the same time.
    let same = fixture.build(5, "default", "5", 30)?;
    fixture.output(&same, &link)?;
    assert_eq!(fixture.collect()?, 1);
    assert!(builds[2].exists() != same.exists());
    fs::remove_file(&link)?;
    assert_eq!(fixture.collect()?, 1);
    Ok(())
}

#[test]
fn an_out_link_rather_keeps_a_build_with_its_inputs() -> Result<()> {
    let fixture = Fixture::new()?;
    let link = fixture.data.join("result");
    let place = (&*fixture.root, &*fixture.data);
    let emptied = fixture.build(1, "default", "one", 30)?;
    fixture.output(&emptied, &link)?;
    generation::mark_spent(&emptied)?;
    super::super::remove_inputs(place.0, place.1, Pass::Automatic)?;
    fixture.build(2, "default", "last", 0)?;
    // Better than none.
    assert_eq!(fixture.collect()?, 0);
    let complete = fixture.build(3, "default", "two", 60)?;
    fixture.output(&complete, &link)?;
    assert_eq!(fixture.collect()?, 1);
    assert!(complete.exists() && !emptied.exists());
    // Its inputs are about to go.
    let spent = fixture.build(4, "default", "three", 30)?;
    fixture.output(&spent, &link)?;
    generation::mark_spent(&spent)?;
    assert_eq!(fixture.collect()?, 1);
    assert!(complete.exists() && !spent.exists());
    Ok(())
}

#[test]
fn keeps_the_builds_that_the_command_is_about_to_use() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 90)?;
    let other = fixture.build(2, "default", "two", 60)?;
    fixture.build(3, "default", "three", 30)?;
    assert_eq!(fixture.collect_using(Some("one"))?, 1);
    assert!(old.exists() && !other.exists());
    assert_eq!(fixture.collect()?, 1);
    Ok(())
}

#[test]
fn a_dry_run_changes_nothing() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 90)?;
    fixture.build(2, "default", "two", 0)?;
    let runtime = fixture.root.join("runtime");
    let list = || {
        let mut names: Vec<_> = walkdir::WalkDir::new(&fixture.root)
            .into_iter()
            .map(|entry| entry.unwrap().into_path())
            .collect();
        names.sort();
        names
    };
    let before = list();
    assert!(!runtime.join("builds").exists());
    let place = (&*fixture.root, &*fixture.data);
    let pass = Pass::OnDemand {
        dry_run: true,
        now: false,
    };
    assert_eq!(collect(place, fixture.now, None, pass)?, 1);
    assert_eq!(list(), before);
    assert!(old.exists());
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
fn a_build_that_another_cleanup_took_is_no_error() -> Result<()> {
    let fixture = Fixture::new()?;
    let dir = fixture.finished(1)?;
    let selection = selections(
        &fixture.root,
        &fixture.data,
        fixture.now,
        &mut Errors::default(),
    )?
    .list
    .remove(0);
    fs::rename(&dir, fixture.root.join("taken"))?;
    assert!(
        selection
            .leftovers(fixture.now, super::super::GRACE)?
            .is_empty()
    );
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
    // Also of several without a pin, of the same sources.
    let dir = fixture.finished(101)?;
    let unpinned = || -> Result<usize> { Ok(fs::read_dir(&dir)?.count() - 1) };
    let abandon = || -> Result<()> {
        for n in 0..BATCH + 2 {
            let build = dir.join(format!("{n:0>16}"));
            private_dir(&build)?;
            fs::write(build.join("receipt"), "{}")?;
            fs::File::open(build)?.set_modified(fixture.now - DAY * 8)?;
        }
        Ok(())
    };
    abandon()?;
    fixture.collect()?;
    assert_eq!(unpinned()?, 2);
    fixture.collect()?;
    assert_eq!(unpinned()?, 0);
    abandon()?;
    let place = (&*fixture.root, &*fixture.data);
    collect(
        place,
        fixture.now,
        None,
        Pass::OnDemand {
            dry_run: false,
            now: false,
        },
    )?;
    assert_eq!(unpinned()?, 0);
    Ok(())
}

#[test]
fn on_demand_removes_everything_and_a_dry_run_nothing() -> Result<()> {
    let fixture = Fixture::new()?;
    for key in 0..=BATCH as u8 {
        fixture.build(key, "default", &key.to_string(), 90)?;
    }
    fixture.build(100, "default", "last", 0)?;
    let run = |dry_run| {
        let pass = Pass::OnDemand {
            dry_run,
            now: false,
        };
        collect((&fixture.root, &fixture.data), fixture.now, None, pass)
    };
    let kept = || {
        fs::read_dir(fixture.root.join("runtime/local"))
            .unwrap()
            .count()
    };
    assert_eq!((run(true)?, kept()), (BATCH + 1, BATCH + 2));
    // It says so if it can't.
    let held = hold(&fixture.root)?;
    assert!(run(false).is_err());
    drop(held);
    assert_eq!((run(false)?, kept()), (BATCH + 1, 1));
    // With nothing to do it needs no lock.
    let _held = hold(&fixture.root)?;
    assert_eq!(run(false)?, 0);
    Ok(())
}

#[test]
fn removes_the_last_build_of_a_deleted_project() -> Result<()> {
    let fixture = Fixture::new()?;
    let project = |name: &str| fixture.projects.join(name);
    for name in ["deleted", "recent", "moved", "file", "link", "future"] {
        fs::create_dir(project(name))?;
    }
    let deleted = fixture.build_in("deleted", 1, "default", "one", 7)?;
    let recent = fixture.build_in("recent", 2, "default", "one", 6)?;
    let moved = fixture.build_in("moved", 3, "default", "one", 7)?;
    let kept = [
        fixture.build(4, "default", "one", 300)?,
        fixture.build_in("file", 5, "default", "one", 300)?,
        fixture.build_in("link", 6, "default", "one", 300)?,
        fixture.build_in("future", 7, "default", "one", 0)?,
    ];
    let file = fs::File::options()
        .write(true)
        .open(kept[3].join(".origin.json"))?;
    file.set_modified(fixture.now + DAY * 400)?;
    fs::rename(project("moved"), project("new-name"))?;
    for name in ["deleted", "recent", "file", "link", "future"] {
        fs::remove_dir(project(name))?;
    }
    fs::write(project("file"), "")?;
    symlink("nowhere", project("link"))?;
    assert_eq!(fixture.collect()?, 2);
    assert!(!deleted.exists() && !moved.exists());
    assert!(recent.exists() && kept.iter().all(|dir| dir.exists()));
    fixture.used(&recent, 7)?;
    assert_eq!(fixture.collect()?, 1);
    Ok(())
}

#[test]
fn a_project_that_may_only_be_out_of_reach_is_not_deleted() -> Result<()> {
    let fixture = Fixture::new()?;
    let disk = fixture.projects.join("disk");
    let project = disk.join("project");
    fs::create_dir_all(&project)?;
    let build = fixture.build_in("disk/project", 1, "default", "one", 90)?;
    // No access to the folder above, which root has anyway.
    if !nix::unistd::geteuid().is_root() {
        fs::set_permissions(&disk, fs::Permissions::from_mode(0o000))?;
        let removed = fixture.collect();
        fs::set_permissions(&disk, fs::Permissions::from_mode(0o755))?;
        assert_eq!(removed?, 0);
    }
    let record = build.join(".origin.json");
    let text = fs::read_to_string(&record)?;
    let mut origin: serde_json::Value = serde_json::from_str(&text)?;
    let device = origin["device"].as_u64().unwrap();
    origin["device"] = (device + 1).into();
    fs::write(&record, origin.to_string())?;
    fixture.used(&build, 20)?;
    fs::remove_dir(&project)?;
    // Other disks are beside it, as in /Volumes on a Mac.
    fs::create_dir(disk.join("other"))?;
    assert_eq!(fixture.collect()?, 0);
    // An empty mount point, which is on another disk than the project was.
    fs::remove_dir(disk.join("other"))?;
    assert_eq!(fixture.collect()?, 0);
    // The folder above is gone too, as with a disk that the system mounts by its name.
    fs::remove_dir(&disk)?;
    assert_eq!(fixture.collect()?, 0);
    // Not with --now either, which waits for nothing else.
    let now = Pass::OnDemand {
        dry_run: false,
        now: true,
    };
    let collect_now = || {
        let place = (&*fixture.root, &*fixture.data);
        collect(place, fixture.now, None, now)
    };
    assert_eq!(collect_now()?, 0);
    assert!(build.exists());
    // What is left is on its disk, so that isn't missing.
    origin["device"] = device.into();
    fs::write(&record, origin.to_string())?;
    fixture.used(&build, 20)?;
    assert_eq!(fixture.collect()?, 1);
    // One that stays out of reach goes after 30 days without use.
    fs::create_dir_all(&project)?;
    let build = fixture.build_in("disk/project", 2, "default", "one", 0)?;
    let record = build.join(".origin.json");
    fs::write(
        &record,
        origin.to_string().replace(&device.to_string(), "1"),
    )?;
    fs::remove_dir_all(&disk)?;
    fixture.used(&build, 29)?;
    assert_eq!((fixture.collect()?, collect_now()?), (0, 0));
    fixture.used(&build, 30)?;
    assert_eq!(fixture.collect()?, 1);
    Ok(())
}

#[test]
fn a_build_without_its_inputs_goes_with_the_note_of_that() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.build(1, "default", "one", 90)?;
    fixture.build(2, "default", "two", 0)?;
    generation::mark_spent(&old)?;
    super::super::remove_inputs(&fixture.root, &fixture.data, Pass::Automatic)?;
    let id = "a".repeat(16);
    assert!(!old.join(&id).join("store").exists() && old.join(&id).join("receipt").exists());
    assert_eq!(fixture.removing()?, 0);
    let selections = selections(
        &fixture.root,
        &fixture.data,
        fixture.now,
        &mut Errors::default(),
    )?;
    let selection = selections.list.iter().find(|s| s.dir == old).unwrap();
    assert!(selection.is_finished && old.join(".emptied").exists());
    // Interrupted before it moves the folder. The next build in it has its inputs.
    selection.forget()?;
    assert!(!fixture.pin(&old).exists() && !old.join(".emptied").exists());
    Ok(())
}

#[test]
fn unfinished_builds_are_removed_at_once_but_not_through_a_link() -> Result<()> {
    let fixture = Fixture::new()?;
    let build = fixture.build(1, "default", "one", 0)?;
    let killed = build.join("b".repeat(16));
    fs::create_dir(&killed)?;
    let local = fixture.root.join("runtime/local");
    let elsewhere = fixture.data.join("elsewhere");
    fs::rename(&local, &elsewhere)?;
    symlink(&elsewhere, &local)?;
    let remove = |dry_run| super::super::remove_unfinished(&fixture.root, dry_run);
    assert!(remove(false).is_err() && killed.exists());
    fs::remove_file(&local)?;
    fs::rename(&elsewhere, &local)?;
    // A build that runs holds the root, which does not matter here.
    let _held = hold(&fixture.root)?;
    assert_eq!(remove(true)?.0, 1);
    assert!(killed.exists());
    assert_eq!(remove(false)?.0, 1);
    assert!(!killed.exists() && build.join("a".repeat(16)).exists());
    Ok(())
}

#[test]
fn on_demand_takes_the_inputs_of_a_tool_that_works() -> Result<()> {
    let fixture = Fixture::new()?;
    let tool = fixture.finished(1)?;
    generation::mark_spent(&tool)?;
    // Its tool was not tried yet.
    let other = fixture.finished(2)?;
    let run = |dry_run| {
        let pass = Pass::OnDemand {
            dry_run,
            now: false,
        };
        super::super::remove_inputs(&fixture.root, &fixture.data, pass)
    };
    let work = tool.join("a".repeat(16));
    assert_eq!(run(true)?, 1);
    assert!(work.join("store/pkg/file").exists() && generation::is_spent(&tool));
    assert!(!fixture.root.join("runtime/builds").exists());
    assert_eq!(run(false)?, 1);
    assert!(!work.join("store").exists() && work.join("receipt").exists());
    assert!(interrupted(&fixture.root.join("runtime/builds"))?.is_empty());
    assert!(other.join("a".repeat(16)).join("store").exists());
    assert_eq!(run(false)?, 0);
    Ok(())
}

#[test]
fn inputs_go_again_after_an_interrupted_removal_and_a_new_install() -> Result<()> {
    let fixture = Fixture::new()?;
    let tool = fixture.finished(1)?;
    generation::mark_spent(&tool)?;
    // Stopped before it deleted them.
    let builds = fixture.root.join("runtime/builds");
    let records = Records::open(&fixture.root)?;
    let place = (&*records.dir, REMOVING);
    assert_eq!(
        generation::take_inputs(&fixture.data, &tool, place)?.len(),
        1
    );
    drop(records);
    // The install makes the folders again, for the finished build.
    let store = tool.join("a".repeat(16)).join("store");
    private_dir(&store)?;
    generation::mark_spent(&tool)?;
    let place = (&*fixture.root, &*fixture.data);
    let pass = Pass::OnDemand {
        dry_run: false,
        now: false,
    };
    let (_, errors) = super::super::remove_finished(place.0, place.1, fixture.now, None, pass);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(!store.exists() && interrupted(&builds)?.is_empty());
    Ok(())
}

#[test]
fn a_failed_step_does_not_stop_the_others() -> Result<()> {
    let fixture = Fixture::new()?;
    // Its inputs can't be found, as its pin is damaged.
    let broken = fixture.finished(1)?;
    generation::mark_spent(&broken)?;
    write_private(&fixture.pin(&broken), b"damaged")?;
    fs::create_dir(fixture.projects.join("gone"))?;
    let gone = fixture.build_in("gone", 2, "one", "old", 9)?;
    fs::remove_dir(fixture.projects.join("gone"))?;
    let left = fixture.root.join("runtime/builds/.removing-a-store");
    private_dir(left.parent().unwrap())?;
    fs::create_dir(&left)?;
    let pass = Pass::OnDemand {
        dry_run: false,
        now: false,
    };
    let run =
        || super::super::remove_finished(&fixture.root, &fixture.data, fixture.now, None, pass);
    let (_, errors) = run();
    assert!(!left.exists() && !gone.exists() && broken.exists());
    // Whoever asked has to know, but not twice.
    let err = super::super::all_done(errors).unwrap_err().to_string();
    assert_eq!(
        err.matches("invalid local Nix build pin").count(),
        1,
        "{err}"
    );
    assert!(super::super::all_done(Vec::new()).is_ok());
    Ok(())
}

#[test]
fn a_build_that_cannot_be_read_does_not_keep_the_others() -> Result<()> {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let bad = fixture.build(1, "one", "same", 0)?;
    fixture.build(2, "two", "old", 9)?;
    fixture.build(3, "two", "new", 8)?;
    // Its files can be opened, but not listed.
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o300))?;
    let place = (&*fixture.root, &*fixture.data);
    let local = fixture.root.join("runtime/local");
    let left = || -> Result<usize> { Ok(fs::read_dir(&local)?.count()) };
    let run = |pass| collect(place, fixture.now, None, pass).unwrap_err();
    let err = run(Pass::OnDemand {
        dry_run: true,
        now: false,
    });
    assert!(err.to_string().contains(bad.to_str().unwrap()), "{err}");
    assert_eq!(left()?, 3);
    drop(run(Pass::OnDemand {
        dry_run: false,
        now: false,
    }));
    assert_eq!(left()?, 2);
    // It is still an error when there is nothing else to do, and on its own too.
    fixture.build(2, "two", "old", 9)?;
    drop(run(Pass::Automatic));
    assert_eq!(left()?, 2);
    drop(run(Pass::Automatic));
    private_dir(&bad)
}

#[test]
fn a_tool_with_a_damaged_pin_does_not_keep_the_inputs_of_others() -> Result<()> {
    let fixture = Fixture::new()?;
    let tools = [
        fixture.finished(1)?,
        fixture.finished(2)?,
        fixture.finished(3)?,
    ];
    for tool in &tools {
        generation::mark_spent(tool)?;
    }
    write_private(&fixture.pin(&tools[1]), b"damaged")?;
    let place = (&*fixture.root, &*fixture.data);
    let pass = Pass::OnDemand {
        dry_run: false,
        now: false,
    };
    let err = super::super::remove_inputs(place.0, place.1, pass).unwrap_err();
    assert!(
        err.to_string().contains(tools[1].to_str().unwrap()),
        "{err}"
    );
    let kept = tools.map(|tool| tool.join("a".repeat(16)).join("store").exists());
    assert_eq!(kept, [false, true, false]);
    Ok(())
}

#[test]
fn a_failed_output_cleanup_does_not_skip_the_local_builds() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.build(1, "one", "old", 9)?;
    fixture.build(2, "one", "new", 8)?;
    // The time of the last cleanup of outputs can't be written.
    let records = fixture.root.join("runtime/builds");
    private_dir(&records)?;
    fs::create_dir(records.join(".last-gc"))?;
    let later = fixture.now + DAY * 2;
    let place = (&*fixture.root, &*fixture.data);
    let run = super::super::remove_finished;
    let (count, errors) = run(place.0, place.1, later, None, Pass::Automatic);
    assert_eq!((count.builds, errors.len()), (1, 1), "{errors:?}");
    Ok(())
}

#[test]
fn now_does_not_wait_but_keeps_what_is_in_use() -> Result<()> {
    let fixture = Fixture::new()?;
    let place = (&*fixture.root, &*fixture.data);
    let link = fixture.data.join("result");
    let (old, last) = (
        fixture.build(1, "one", "old", 2)?,
        fixture.build(2, "one", "new", 1)?,
    );
    let linked = fixture.build(3, "two", "old", 2)?;
    let new = fixture.output(&linked, &link)?;
    // The link leads to this copy only.
    let output = fixture.output(&linked, &link)?;
    fixture.build(4, "two", "new", 1)?;
    let later = fixture.now + Duration::from_secs(60);
    let run = |dry_run, now| {
        let pass = Pass::OnDemand { dry_run, now };
        let (count, errors) = super::super::remove_finished(place.0, place.1, later, None, pass);
        assert!(errors.is_empty(), "{errors:?}");
        count.builds
    };
    assert_eq!(run(false, false), 0);
    assert_eq!(run(true, true), 1);
    assert!(new.exists() && old.exists());
    // Also an output that was just built, if nothing links to it.
    assert_eq!(run(false, true), 1);
    assert!(!new.exists() && !old.exists());
    assert!(output.exists() && linked.exists() && last.exists());
    Ok(())
}

#[test]
fn a_dry_run_lists_a_tool_once() -> Result<()> {
    let fixture = Fixture::new()?;
    let flake = fixture.data.join(generation::TOOLS).join("b".repeat(64));
    fs::create_dir_all(&flake)?;
    let tool = fixture.finished(1)?;
    Origin::new((&flake, b""), "one", "default", "package")?.write(&tool)?;
    let link = fixture.data.join("installed");
    let output = fixture.output(&tool, &link)?;
    fs::remove_file(&link)?;
    let id = prefix_id(&output).unwrap();
    write_private(&fixture.pin(&tool).with_extension("build"), id.as_bytes())?;
    fixture.used(&tool, 0)?;
    let later = fixture.now + DAY * 9;
    let place = (&*fixture.root, &*fixture.data);
    let run = |dry_run| {
        collect(
            place,
            later,
            None,
            Pass::OnDemand {
                dry_run,
                now: false,
            },
        )
    };
    // With its inputs, there is more to remove than the output.
    assert_eq!(run(true)?, 1);
    generation::mark_spent(&tool)?;
    assert_eq!(run(true)?, 0);
    let pass = Pass::OnDemand {
        dry_run: false,
        now: false,
    };
    let (count, errors) = super::super::remove_finished(place.0, place.1, later, None, pass);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(count.builds, 0);
    assert!(!output.exists() && !tool.exists());
    Ok(())
}

#[test]
fn a_build_for_a_tool_goes_once_nothing_links_to_it() -> Result<()> {
    let fixture = Fixture::new()?;
    let flake = fixture.data.join(generation::TOOLS).join("b".repeat(64));
    fs::create_dir_all(&flake)?;
    let logical = "/nix/store/11111111111111111111111111111111-tool";
    let tool = fixture.finished(1)?;
    let origin = Origin::new((&flake, b""), "one", "default", "package")?;
    origin.with_output(logical.into()).write(&tool)?;
    let cache = Runtime::open(&fixture.root, "output:test")?;
    let mut prefix = super::super::super::Prefix::new(&fixture.root, &cache.lease)?;
    prefix.retain(logical)?;
    let output = prefix.path.clone();
    drop((prefix, cache));
    let link = fixture.data.join("installed");
    keep(&output, Some(&link))?;
    symlink(&output, &link)?;
    fixture.used(&tool, 90)?;
    assert_eq!(fixture.collect()?, 0);
    // An installed one doesn't make each pass lock the root.
    let place = (&*fixture.root, &*fixture.data);
    let held = hold(&fixture.root)?;
    let on_demand = Pass::OnDemand {
        dry_run: false,
        now: false,
    };
    assert_eq!(collect(place, fixture.now, None, on_demand)?, 0);
    drop(held);
    fs::remove_file(&link)?;
    fixture.used(&tool, 6)?;
    assert_eq!(fixture.collect()?, 0);
    fixture.used(&tool, 7)?;
    assert_eq!(fixture.collect()?, 1);
    assert!(!tool.exists() && !fixture.pin(&tool).exists() && flake.exists());
    Ok(())
}

#[test]
fn an_interrupted_removal_of_a_build_without_inputs_is_finished() -> Result<()> {
    let fixture = Fixture::new()?;
    let id = "a".repeat(16);
    // Stopped after the pin of the build.
    let emptied = |key| -> Result<PathBuf> {
        let dir = fixture.finished(key)?;
        generation::mark_spent(&dir)?;
        super::super::remove_inputs(&fixture.root, &fixture.data, Pass::Automatic)?;
        fs::remove_file(fixture.pin(&dir))?;
        assert!(dir.join(&id).join("receipt").exists() && dir.join(".emptied").exists());
        Ok(dir)
    };
    // The pin of its output is still there, and leads the next pass to it.
    let dir = emptied(1)?;
    let build = fixture.pin(&dir).with_extension("build");
    let output = "b".repeat(roots::ID_LEN);
    write_private(&build, output.as_bytes())?;
    super::super::forget(&fixture.root, &fixture.data, &output, "/nix/store/none")?;
    assert!(!build.exists() && !dir.join(&id).exists() && !dir.join(".emptied").exists());
    // With no pin at all, it goes when it is old enough.
    let dir = emptied(2)?;
    fs::File::open(dir.join(&id))?.set_modified(fixture.now)?;
    assert_eq!(fixture.collect()?, 0);
    fs::File::open(dir.join(&id))?.set_modified(fixture.now - DAY * 8)?;
    assert_eq!(fixture.collect()?, 1);
    assert!(!dir.join(&id).exists());
    Ok(())
}
