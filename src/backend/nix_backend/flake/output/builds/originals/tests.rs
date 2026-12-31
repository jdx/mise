use super::super::GRACE;
use super::*;
use crate::backend::nix_backend::flake::runtime::{Runtime, receipt_file};
use std::os::unix::fs::PermissionsExt;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const NOW: Pass = Pass::OnDemand {
    dry_run: false,
    now: true,
};

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    now: SystemTime,
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn name(n: u8) -> String {
    format!("{}-pkg", char::from(b'0' + n).to_string().repeat(32))
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let (root, data) = (base.join("root"), base.join("data"));
        private_dir(&root);
        private_dir(&data);
        fs::write(root.join(".mise-data"), data.as_os_str().as_encoded_bytes()).unwrap();
        drop(Runtime::open_private(&root, "output:test").unwrap());
        let fixture = Self {
            _temp: temp,
            root,
            data,
            now: SystemTime::now(),
        };
        for n in 1..=5 {
            let package = fixture.package(n);
            fs::write(&package, "contents").unwrap();
            fs::set_permissions(&package, fs::Permissions::from_mode(0o444)).unwrap();
        }
        fixture
    }

    fn package(&self, n: u8) -> PathBuf {
        self.root.join("runtime/store").join(name(n))
    }

    /// The numbers of the packages that are there.
    fn packages(&self) -> Vec<u8> {
        (1..=5).filter(|n| self.package(*n).exists()).collect()
    }

    /// A receipt for `key` that needs `packages`.
    fn receipt(&self, key: &str, packages: &[u8]) -> PathBuf {
        let (kind, path) = key.rsplit_once(':').unwrap();
        let field = if kind.ends_with("shell") {
            "drv_path"
        } else {
            "root"
        };
        let narinfos = packages.iter().map(|n| {
            let info = format!("StorePath: {}\nURL: nar/x\n", logical(&name(*n)));
            (format!("{n}.narinfo"), info.into())
        });
        let narinfos: serde_json::Map<String, serde_json::Value> = narinfos.collect();
        let receipt = serde_json::json!({ field: path, "narinfos": narinfos });
        let file = receipt_file(&self.root.join("runtime"), key);
        fs::write(&file, receipt.to_string()).unwrap();
        file
    }

    fn record(&self, drv: &str) {
        let shells = self.root.join("runtime/shells");
        private_dir(&shells);
        let flake = self.data.join("project");
        fs::create_dir_all(&flake).unwrap();
        fs::write(flake.join("flake.nix"), "{ }").unwrap();
        let record = serde_json::json!({
            "format": 1, "mise": "0", "drv": drv, "attribute": "default", "dir": flake,
            "root": flake, "slot": 0, "variables": {}, "reads": [], "index": null, "more": false,
            "device": flake.metadata().unwrap().dev(),
        });
        fs::write(shells.join("a.json"), record.to_string()).unwrap();
    }

    fn collect(&self, now: SystemTime, pass: Pass) -> Result<usize> {
        Ok(collect((&self.root, &self.data), now, pass, None)?.packages)
    }
}

#[test]
fn what_a_recorded_shell_or_an_output_needs_stays() -> Result<()> {
    let fixture = Fixture::new();
    let shell = fixture.receipt("shell:/nix/store/a.drv", &[1, 2]);
    // The identity of a shell with shared inputs.
    fixture.record("/nix/store/a.drv shared 7");
    let output = fixture.receipt("output:/nix/store/b", &[3]);
    let prefix = fixture.root.join("ab");
    private_dir(&prefix);
    super::super::enroll(&prefix, "/nix/store/b")?;
    let gone = fixture.receipt("shell:/nix/store/c.drv", &[2, 4]);
    let system = fixture.receipt("system-store:shell:/nix/store/c.drv", &[5]);

    let dry = Pass::OnDemand {
        dry_run: true,
        now: true,
    };
    assert_eq!(fixture.collect(fixture.now, dry)?, 2);
    assert_eq!(fixture.packages(), [1, 2, 3, 4, 5]);
    assert!(gone.exists());

    assert_eq!(fixture.collect(fixture.now, NOW)?, 2);
    assert_eq!(fixture.packages(), [1, 2, 3]);
    assert!(shell.exists() && output.exists() && system.exists() && !gone.exists());

    fs::remove_file(fixture.data.join("project/flake.nix"))?;
    // It went before, or would go before.
    let receipt = fs::read_to_string(&output)?.replacen("{", "{\"build_id\":\"ab\",", 1);
    fs::write(&output, receipt)?;
    fs::write(prefix.join(super::super::MARKER), "/nix/store/b")?;
    let later = fixture.now + Duration::from_secs(60);
    assert_eq!(fixture.collect(later, dry)?, 3);
    fs::remove_dir_all(&prefix)?;
    assert_eq!(fixture.collect(fixture.now, NOW)?, 3);
    assert!(fixture.packages().is_empty() && !shell.exists() && !output.exists());
    Ok(())
}

#[test]
fn what_an_output_without_a_record_needs_stays() -> Result<()> {
    let fixture = Fixture::new();
    let output = fixture.receipt("output:/nix/store/b", &[3]);
    let receipt = fs::read_to_string(&output)?.replacen("{", "{\"build_id\":\"ab\",", 1);
    fs::write(&output, receipt)?;
    // As an older mise made it.
    private_dir(&fixture.root.join("ab"));
    assert_eq!(fixture.collect(fixture.now, NOW)?, 4);
    assert_eq!(fixture.packages(), [3]);
    fs::remove_dir(fixture.root.join("ab"))?;
    assert_eq!(fixture.collect(fixture.now, NOW)?, 1);
    Ok(())
}

#[test]
fn others_go_after_seven_days_without_use() -> Result<()> {
    let fixture = Fixture::new();
    let old = fixture.receipt("shell:/nix/store/a.drv", &[1]);
    let used = fixture.receipt("output:/nix/store/b", &[2]);
    let age = |path: &Path, time| {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    };
    age(&old, fixture.now - DAY * 30);
    // An older mise noted no uses, so the time counts from the first look.
    assert_eq!(fixture.collect(fixture.now, Pass::Automatic)?, 0);
    assert!(old.exists());
    let later = fixture.now + GRACE + DAY;
    age(&used, later - DAY);
    assert_eq!(fixture.collect(later, Pass::Automatic)?, 4);
    assert_eq!(fixture.packages(), [2]);
    assert!(!old.exists() && used.exists());
    // At most once a day.
    fs::remove_file(&used)?;
    assert_eq!(fixture.collect(later, Pass::Automatic)?, 0);
    assert_eq!(fixture.collect(later + DAY, Pass::Automatic)?, 1);
    Ok(())
}

#[test]
fn a_dry_run_counts_the_last_use_that_only_a_shell_record_knows() -> Result<()> {
    let fixture = Fixture::new();
    let receipt = fixture.receipt("shell:/nix/store/a.drv", &[1, 2, 3, 4, 5]);
    fixture.record("/nix/store/a.drv shared 7");
    fs::remove_file(fixture.data.join("project/flake.nix"))?;
    let runtime = fixture.root.join("runtime");
    File::create(runtime.join(SINCE))?.set_modified(fixture.now - DAY * 20)?;
    for (path, days) in [(&receipt, 10), (&runtime.join("shells/a.json"), 1)] {
        let file = File::options().write(true).open(path)?;
        file.set_modified(fixture.now - DAY * days)?;
    }
    let noted = receipt.metadata()?.modified()?;
    let [dry, real] = [true, false].map(|dry_run| Pass::OnDemand {
        dry_run,
        now: false,
    });
    let later = fixture.now + DAY * 30;
    // The packages themselves are new.
    assert_eq!(fixture.collect(fixture.now, dry)?, 0);
    assert_eq!(due(&fixture.root, fixture.now, dry)?.receipts.len(), 0);
    assert_eq!(due(&fixture.root, later, dry)?.receipts.len(), 1);
    assert_eq!(receipt.metadata()?.modified()?, noted);
    assert_eq!(fixture.collect(fixture.now, real)?, 0);
    assert!(receipt.exists() && receipt.metadata()?.modified()? > noted);
    assert_eq!(fixture.collect(later, real)?, 5);
    Ok(())
}

#[test]
fn nothing_goes_if_a_receipt_or_a_marker_says_that_it_may_be_in_use() -> Result<()> {
    let fixture = Fixture::new();
    let damaged = fixture.receipt("shell:/nix/store/a.drv", &[1]);
    fs::write(&damaged, "damaged")?;
    let err = fixture.collect(fixture.now, NOW).unwrap_err();
    assert!(format!("{err:#}").contains(&damaged.display().to_string()));
    assert_eq!(fixture.packages().len(), 5);
    fs::remove_file(&damaged)?;

    let marker = fixture.root.join("runtime/store/.mise-running-test");
    fs::write(&marker, "")?;
    let receipt = fixture.receipt("shell:/nix/store/a.drv", &[1]);
    assert!(fixture.collect(fixture.now, NOW).is_err());
    stamp(&fixture.root, SINCE, fixture.now)?;
    let later = fixture.now + GRACE + DAY;
    assert!(fixture.collect(later, Pass::Automatic).is_err());
    assert!(receipt.exists());
    fs::remove_file(&marker)?;

    let runtime = Runtime::open_private(&fixture.root, "output:test")?;
    assert!(fixture.collect(fixture.now, NOW).is_err());
    assert_eq!(fixture.packages().len(), 5);
    drop(runtime);
    assert_eq!(fixture.collect(fixture.now, NOW)?, 5);
    Ok(())
}

#[test]
fn a_shell_record_that_can_not_be_read_keeps_all_downloads() -> Result<()> {
    let fixture = Fixture::new();
    let receipt = fixture.receipt("shell:/nix/store/a.drv", &[1]);
    fixture.record("/nix/store/a.drv");
    let record = fixture.root.join("runtime/shells/a.json");
    fs::write(&record, "damaged")?;
    let err = fixture.collect(fixture.now, NOW).unwrap_err();
    assert!(format!("{err:#}").contains(&record.display().to_string()));
    assert!(record.exists() && receipt.exists());
    assert_eq!(fixture.packages().len(), 5);
    fs::remove_file(&record)?;
    assert_eq!(fixture.collect(fixture.now, NOW)?, 5);
    Ok(())
}

#[test]
fn the_automatic_cleanup_stops_after_its_time_until_another_day() -> Result<()> {
    let fixture = Fixture::new();
    let place = (&*fixture.root, &*fixture.data);
    let left = || left(&fixture.root).map(|left| left.len());
    let days = |n: u32| fixture.now + GRACE + DAY * n;
    stamp(&fixture.root, SINCE, fixture.now)?;
    let pass = |day| {
        let until = Some(Instant::now());
        collect(place, days(day), Pass::Automatic, until).map(|removed| removed.packages)
    };
    // Those that an earlier pass had no time to delete.
    let builds = Records::open(&fixture.root)?.dir.clone();
    for n in 1..=3 {
        fs::create_dir(builds.join(format!("{REMOVING}{OURS}{n}")))?;
    }
    // It moves one, and deletes one.
    assert_eq!(pass(1)?, 1);
    assert_eq!((fixture.packages().len(), left()?), (4, 3));
    // Neither the next command nor another cleanup goes on.
    assert_eq!((pass(1)?, left()?), (0, 3));
    assert!(super::super::generations::interrupted(&builds)?.is_empty());
    assert_eq!((pass(2)?, left()?), (1, 3));
    // Without a limit, all of it goes.
    assert_eq!((fixture.collect(days(2), NOW)?, left()?), (3, 0));
    Ok(())
}

#[test]
fn after_an_error_the_automatic_cleanup_waits_for_another_day() -> Result<()> {
    let fixture = Fixture::new();
    let damaged = fixture.receipt("shell:/nix/store/a.drv", &[1]);
    fs::write(&damaged, "damaged")?;
    assert!(fixture.collect(fixture.now, Pass::Automatic).is_err());
    assert_eq!(fixture.collect(fixture.now, Pass::Automatic)?, 0);
    assert!(fixture.collect(fixture.now + DAY, Pass::Automatic).is_err());
    Ok(())
}
