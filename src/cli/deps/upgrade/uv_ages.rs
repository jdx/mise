//! The release age that a uv project has of its own, next to mise's.
//!
//! uv writes the cutoff it resolved with to uv.lock, and `uv lock --check` and
//! `uv sync --locked` refuse a lockfile whose cutoffs are not the ones the project
//! configures. A cutoff that mise passes is never that. So mise has uv lock an empty
//! project with the same settings, which shows what uv records for them. The update
//! goes by the stricter of the two, and what uv recorded for the settings takes the
//! place of mise's cutoff after it.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::ops::Range;
use std::path::Path;

use jdx_err::{Result, bail, err};
use jiff::{Span, Timestamp, tz::TimeZone};
use serde::Deserialize;

use super::{DepsCommand, ProjectLock, private_tempdir, probe};
use crate::cli::upgrade_pr::lock_changes::all_packages;

/// What uv.lock records about the release age.
const KEYS: [&str; 3] = [
    "exclude-newer",
    "exclude-newer-span",
    "exclude-newer-package",
];

/// Until when a release may have been published, for an update with uv.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Ages {
    /// For every package that is not in `packages`. None when there is no limit.
    global: Option<Timestamp>,
    /// The packages the project has a cutoff of its own for, or an exemption.
    packages: BTreeMap<String, Option<Timestamp>>,
    /// Whether `global` is mise's, which uv has to be told.
    is_from_mise: bool,
}

impl Ages {
    /// The cutoffs of a project for which uv writes `lock`, with the one of mise.
    pub(super) fn new(lock: &str, cutoff: Timestamp, now: Timestamp) -> Result<Self> {
        #[derive(Deserialize)]
        struct Lock {
            #[serde(default)]
            options: Options,
        }
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "kebab-case", default)]
        struct Options {
            exclude_newer: Option<Timestamp>,
            exclude_newer_span: Option<String>,
            exclude_newer_package: BTreeMap<String, toml::Value>,
        }
        // The date next to a duration has no meaning, and newer versions of uv write
        // one that is the same for all.
        let until = |span: Option<&str>, date: Option<Timestamp>| -> Result<Option<Timestamp>> {
            let Some(span) = span else { return Ok(date) };
            let span: Span = span.parse()?;
            let until = now
                .to_zoned_datetime(TimeZone::UTC)
                .checked_sub(span.abs())?;
            Ok(Some(until.timestamp()))
        };
        let options = toml::from_str::<Lock>(lock)?.options;
        let mut ages = Self::of_mise(cutoff, now);
        let own = until(options.exclude_newer_span.as_deref(), options.exclude_newer)?;
        if let Some(own) = own
            && ages.global.is_none_or(|cutoff| own <= cutoff)
        {
            ages.global = Some(own);
            ages.is_from_mise = false;
        }
        for (name, package) in options.exclude_newer_package {
            let text = |key: &str| package.get(key).and_then(toml::Value::as_str);
            let until = match &package {
                // Only ever false.
                toml::Value::Boolean(_) => None,
                toml::Value::String(date) => Some(date.parse()?),
                _ => until(text("span"), text("timestamp").map(str::parse).transpose()?)?,
            };
            ages.packages.insert(name, until);
        }
        Ok(ages)
    }

    /// The cutoffs of a project without any. An age of zero is a date in the future,
    /// which holds nothing back.
    pub(super) fn of_mise(cutoff: Timestamp, now: Timestamp) -> Self {
        let global = Some(cutoff).filter(|cutoff| *cutoff < now);
        Self {
            global,
            packages: BTreeMap::new(),
            is_from_mise: global.is_some(),
        }
    }

    /// Until when a release of `name` may have been published, if that is limited.
    pub(super) fn cutoff(&self, name: &str) -> Option<Timestamp> {
        let own = self.packages.get(name).copied();
        own.unwrap_or(self.global)
    }

    /// Whether any release can be too young.
    pub(super) fn has_limit(&self) -> bool {
        self.global.is_some() || self.packages.values().any(Option::is_some)
    }

    /// `cmd`, an update with uv, with the cutoff that the project does not have.
    pub(super) fn apply(&self, cmd: &DepsCommand) -> DepsCommand {
        let mut cmd = cmd.clone();
        if let Some(cutoff) = self.global.filter(|_| self.is_from_mise) {
            cmd.args.push(format!("--exclude-newer={cutoff}"));
        }
        cmd
    }
}

/// Runs `uv lock` with `args` for the project in `dir`, as `cmd` would run in `root`,
/// so that a path in the environment leads to the same place.
pub(super) fn uv_lock(
    cmd: &DepsCommand,
    env: &BTreeMap<String, String>,
    remove: &BTreeSet<String>,
    root: &Path,
    dir: &Path,
    args: &[&str],
) -> Result<()> {
    let mut cmd = cmd.clone();
    if dir != root {
        let dir = dir.to_string_lossy().into_owned();
        cmd.env.insert("UV_PROJECT".into(), dir);
    }
    let output = probe(&cmd, env, remove, root, &[&["lock"], args].concat())?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

impl ProjectLock {
    /// Runs `cmd`, an update with uv, and leaves uv.lock as the project's own
    /// configuration has it. `uv_lock` runs `uv lock` for the project in a directory,
    /// with some more arguments.
    pub(super) async fn update_uv_project(
        &self,
        cmd: &DepsCommand,
        execute: impl Fn(&DepsCommand) -> Result<()>,
        uv_lock: impl Fn(&Path, &[&str]) -> Result<()>,
    ) -> Result<()> {
        let before = std::fs::read_to_string(&self.lockfile)?;
        let (own, ages) = self.uv_ages(&uv_lock)?;
        let is_overridden = Cell::new(false);
        let execute = |cmd: &DepsCommand| {
            let mut args = cmd.args.iter();
            if args.any(|arg| arg.starts_with("--exclude-newer")) {
                is_overridden.set(true);
            }
            execute(cmd)
        };
        self.update_uv(cmd, &ages, execute).await?;
        if is_overridden.get()
            && let Err(err) = self.restore_ages(&before, own, &uv_lock)
        {
            warn!("`uv lock --check` may not accept the updated uv.lock: {err:#}");
        }
        Ok(())
    }

    /// The lockfile uv writes for an empty project with the settings of this one, and
    /// the cutoffs an update goes by. Without the first, those are only mise's.
    pub(super) fn uv_ages(
        &self,
        uv_lock: impl Fn(&Path, &[&str]) -> Result<()>,
    ) -> Result<(Result<String>, Ages)> {
        let Some(cutoff) = self.cutoff else {
            return Ok((Err(err!("there is no release age")), Ages::default()));
        };
        let now = Timestamp::now();
        let asked = self.ask_uv_ages(uv_lock).and_then(|own| {
            let ages = Ages::new(&own, cutoff, now)?;
            Ok((own, ages))
        });
        Ok(match asked {
            Ok((own, ages)) => (Ok(own), ages),
            Err(err) => {
                debug!("could not ask uv for the release age of the project: {err:#}");
                (Err(err), Ages::of_mise(cutoff, now))
            }
        })
    }

    /// What uv records for the settings of the project. It has no requirements, so uv
    /// has nothing to resolve, and lists the cutoff of every package that has one.
    fn ask_uv_ages(&self, uv_lock: impl Fn(&Path, &[&str]) -> Result<()>) -> Result<String> {
        let root = self.manifest.parent().expect("absolute manifest path");
        let temp = private_tempdir()?;
        let dir = dunce::canonicalize(temp.path())?;
        for (name, text) in empty_project(root)? {
            std::fs::write(dir.join(name), text)?;
        }
        uv_lock(&dir, &[])?;
        Ok(std::fs::read_to_string(dir.join("uv.lock"))?)
    }

    /// Has uv.lock record the project's cutoffs, and asks uv whether it takes that.
    /// Those are in `own`. `before` is the lockfile ahead of the update.
    fn restore_ages(
        &self,
        before: &str,
        own: Result<String>,
        uv_lock: impl Fn(&Path, &[&str]) -> Result<()>,
    ) -> Result<()> {
        let own = own?;
        let root = self.manifest.parent().expect("absolute manifest path");
        let resolved = std::fs::read_to_string(&self.lockfile)?;
        let accepts = |own: &str| -> Result<()> {
            let restored = with_ages_of(&resolved, own)?;
            self.check_files()?;
            crate::file::write_atomic(&self.lockfile, &restored)?;
            uv_lock(root, &["--check"])
        };
        // Some versions of uv write another date next to the same duration each time,
        // and some leave out packages that are not locked. That is no reason to change
        // the file, when uv takes it.
        if is_same_age(before, &own) && accepts(before).is_ok() {
            return Ok(());
        }
        accepts(&own)
    }
}

/// The files of a project without requirements that has the settings about release
/// ages that uv reads for the one at `root`, and runs on the same Python.
fn empty_project(root: &Path) -> Result<Vec<(&'static str, String)>> {
    let read = |path: &Path| match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    };
    let wanted = |settings: &toml::Table| -> toml::Table {
        let is_wanted = |key: &str| key.starts_with("exclude-newer") || key.starts_with("python-");
        let settings = settings.iter().filter(|(key, _)| is_wanted(key));
        settings.map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let mut files = vec![];
    // uv looks no further up than a table of its own, so there always is one.
    let mut own = toml::Table::new();
    for dir in root.ancestors() {
        if let Some(text) = read(&dir.join("uv.toml"))? {
            files.push((
                "uv.toml",
                toml::to_string(&wanted(&toml::from_str(&text)?))?,
            ));
            break;
        }
        // uv skips one that it cannot read.
        let manifest = read(&dir.join("pyproject.toml"))?.unwrap_or_default();
        let manifest: toml::Table = toml::from_str(&manifest).unwrap_or_default();
        let settings = manifest.get("tool").and_then(|tool| tool.get("uv"));
        if let Some(settings) = settings.and_then(toml::Value::as_table) {
            own = wanted(settings);
            break;
        }
    }
    let mut project = toml::Table::new();
    project.insert("name".into(), "mise-release-age".into());
    project.insert("version".into(), "0".into());
    let manifest = read(&root.join("pyproject.toml"))?.unwrap_or_default();
    let manifest: toml::Table = toml::from_str(&manifest)?;
    let python = manifest
        .get("project")
        .and_then(|p| p.get("requires-python"));
    if let Some(python) = python {
        project.insert("requires-python".into(), python.clone());
    }
    let tool = toml::Table::from_iter([("uv".to_string(), own.into())]);
    let manifest = toml::Table::from_iter([
        ("project".to_string(), toml::Value::from(project)),
        ("tool".to_string(), tool.into()),
    ]);
    files.push(("pyproject.toml", toml::to_string(&manifest)?));
    for name in [".python-version", ".python-versions"] {
        if let Some(text) = read(&root.join(name))? {
            files.push((name, text));
        }
    }
    Ok(files)
}

/// `lock` with the release age that `own` records, and its other options as they are.
/// uv writes both, so the text can be copied, which leaves no difference in how they
/// are written.
fn with_ages_of(lock: &str, own: &str) -> Result<String> {
    let range = options(lock);
    let kept = Options::new(&lock[range.clone()]);
    let own = Options::new(&own[options(own)]);
    let options = Options {
        others: kept.others,
        ages: own.ages,
        tables: kept.tables,
        packages: own.packages,
    };
    let mut restored = lock.to_string();
    restored.replace_range(range, &options.to_string());

    let others = |text: &str| -> Result<(toml::Table, toml::Table)> {
        let mut lock: toml::Table = toml::from_str(text)?;
        let options = lock.remove("options").unwrap_or(toml::Table::new().into());
        let toml::Value::Table(mut options) = options else {
            bail!("its options are not a table");
        };
        options.retain(|key, _| !KEYS.contains(&key));
        Ok((lock, options))
    };
    if others(lock)? != others(&restored)? {
        return Err(err!(
            "mise cannot tell its release age from its other options"
        ));
    }
    Ok(restored)
}

/// The lines of the options in uv.lock, in the order uv writes them.
#[derive(Default)]
struct Options<'a> {
    others: Vec<&'a str>,
    ages: Vec<&'a str>,
    /// Those with a table of their own, with its header.
    tables: Vec<&'a str>,
    /// The table with the release ages of packages.
    packages: Vec<&'a str>,
}

impl<'a> Options<'a> {
    fn new(text: &'a str) -> Self {
        let mut options = Self::default();
        let mut table = "[options]";
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            if line.starts_with('[') {
                table = line.trim_end();
            }
            match table {
                "[options]" if line.starts_with('[') => {}
                "[options]" if line.starts_with("exclude-newer") => options.ages.push(line),
                "[options]" => options.others.push(line),
                "[options.exclude-newer-package]" => options.packages.push(line),
                _ => options.tables.push(line),
            }
        }
        options
    }
}

impl Display for Options<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let lines = [&self.others, &self.ages, &self.tables, &self.packages];
        if lines.iter().all(|lines| lines.is_empty()) {
            return Ok(());
        }
        writeln!(f, "[options]")?;
        for line in lines.into_iter().flatten() {
            if line.starts_with('[') {
                writeln!(f)?;
            }
            writeln!(f, "{line}")?;
        }
        writeln!(f)
    }
}

/// Whether `lock` records the release age that `own` does. A date next to a duration
/// does not count, nor does a package that is not in `lock`.
fn is_same_age(lock: &str, own: &str) -> bool {
    let ages = |text: &str| -> Option<toml::Table> {
        let text: toml::Table = toml::from_str(text).ok()?;
        let options = text.get("options").and_then(toml::Value::as_table);
        let mut ages = options.cloned().unwrap_or_default();
        ages.retain(|key, _| KEYS.contains(&key));
        if ages.contains_key("exclude-newer-span") {
            ages.remove("exclude-newer");
        }
        Some(ages)
    };
    let packages = |ages: &mut toml::Table| -> toml::Table {
        let packages = ages.remove("exclude-newer-package");
        let mut packages = match packages {
            Some(toml::Value::Table(packages)) => packages,
            _ => Default::default(),
        };
        for (_, package) in packages.iter_mut() {
            if let Some(package) = package.as_table_mut()
                && package.contains_key("span")
            {
                package.remove("timestamp");
            }
        }
        packages
    };
    let (Some(mut a), Some(mut b)) = (ages(lock), ages(own)) else {
        return false;
    };
    let (recorded, mut wanted) = (packages(&mut a), packages(&mut b));
    let locked: BTreeSet<String> = all_packages(Path::new("uv.lock"), lock)
        .unwrap_or_default()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    wanted.retain(|name, _| recorded.contains_key(name) || locked.contains::<str>(name));
    a == b && recorded == wanted
}

/// Where the options are in `lock`, a uv.lock, or where they would be: ahead of
/// every other table.
fn options(lock: &str) -> Range<usize> {
    let mut start = None;
    let mut at = 0;
    for line in lock.split_inclusive('\n') {
        // uv indents what is in a list.
        if line.starts_with("[options]") || line.starts_with("[options.") {
            start.get_or_insert(at);
        } else if line.starts_with('[') {
            break;
        }
        at += line.len();
    }
    start.unwrap_or(at)..at
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const NOW: &str = "2026-01-15T12:00:00Z";
    /// Seven days before.
    const CUTOFF: &str = "2026-01-08T12:00:00Z";

    fn date(date: &str) -> Timestamp {
        date.parse().unwrap()
    }

    fn lock(options: &str, version: &str) -> String {
        format!(
            "version = 1\nrevision = 3\nresolution-markers = [\n    \"python_full_version >= '3.14'\",\n]\n\n{options}[[package]]\nname = \"demo\"\nversion = \"{version}\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\n"
        )
    }

    const SPAN: &str = "[options]\nexclude-newer = \"0001-01-01T00:00:00Z\" # This has no effect.\nexclude-newer-span = \"P7D\"\n\n";

    #[test]
    fn the_stricter_age_counts() {
        let global = |options: &str, cutoff: &str| {
            let ages = Ages::new(&lock(options, "1"), date(cutoff), date(NOW)).unwrap();
            (ages.global, ages.is_from_mise)
        };
        let days = |days| SPAN.replace("P7D", days);
        let absolute = |date: &str| format!("[options]\nexclude-newer = \"{date}\"\n\n");
        let mise = (Some(date(CUTOFF)), true);
        let zero = "2099-01-01T00:00:00Z";
        for (options, expected) in [
            (String::new(), mise),
            (days("P3D"), mise),
            (days("PT24H"), mise),
            (days("P7D"), (Some(date(CUTOFF)), false)),
            (days("P2W"), (Some(date("2026-01-01T12:00:00Z")), false)),
            (absolute("2026-01-10T00:00:00Z"), mise),
            (
                absolute("2025-06-01T00:00:00Z"),
                (Some(date("2025-06-01T00:00:00Z")), false),
            ),
        ] {
            assert_eq!(global(&options, CUTOFF), expected, "{options}");
        }
        // An age of zero leaves the project's.
        assert_eq!(global("", zero), (None, false));
        assert_eq!(global(SPAN, zero), (Some(date(CUTOFF)), false));
    }

    #[test]
    fn the_project_has_the_last_word_on_a_package() {
        let options = "[options]\n\n[options.exclude-newer-package]\nany = false\nold = \"2025-06-01T00:00:00Z\"\nweek = { timestamp = \"0001-01-01T00:00:00Z\", span = \"P1D\" }\n\n";
        let ages = |cutoff| Ages::new(&lock(options, "1"), date(cutoff), date(NOW)).unwrap();
        let found = ages(CUTOFF);
        assert_eq!(found.cutoff("any"), None);
        assert_eq!(found.cutoff("old"), Some(date("2025-06-01T00:00:00Z")));
        assert_eq!(found.cutoff("week"), Some(date("2026-01-14T12:00:00Z")));
        assert_eq!(found.cutoff("demo"), Some(date(CUTOFF)));
        let zero = ages("2099-01-01T00:00:00Z");
        assert_eq!(zero.cutoff("demo"), None);
        assert!(zero.has_limit());
        assert!(!Ages::default().has_limit());
        assert!(Ages::new("not a lockfile", date(CUTOFF), date(NOW)).is_err());
    }

    #[test]
    fn the_options_of_uv_replace_those_of_an_update() {
        let absolute = "[options]\nexclude-newer = \"2026-01-08T12:00:00Z\"\n\n[options.exclude-newer-package]\ndemo = \"2026-01-10T12:00:00Z\"\n\n";
        for own in ["", SPAN, absolute] {
            for update in ["", SPAN, absolute] {
                // Neither the order nor the comments change.
                assert_eq!(
                    with_ages_of(&lock(update, "2"), &lock(own, "1")).unwrap(),
                    lock(own, "2")
                );
            }
        }
        let windows = lock(SPAN, "1").replace('\n', "\r\n");
        assert_eq!(
            with_ages_of(&lock(absolute, "2"), &windows).unwrap(),
            lock(SPAN, "2")
        );
        // What else uv records is about how it resolved, and stays.
        let mode = "[options]\nresolution-mode = \"lowest\"\n";
        let tables = "[options.prerelease-package]\nother = \"allow\"\n\n";
        let with_mode = |ages: &str| match ages.split_once("[options]\n") {
            Some((_, ages)) => match ages.split_once("[options.") {
                Some((ages, packages)) => format!("{mode}{ages}{tables}[options.{packages}"),
                None => format!("{mode}{ages}{tables}"),
            },
            None => format!("{mode}\n{tables}"),
        };
        for own in ["", SPAN, absolute] {
            for update in ["", SPAN, absolute] {
                let update = lock(&with_mode(update), "2");
                let expected = lock(&with_mode(own), "2");
                for own in [own, &with_mode(own)] {
                    let restored = with_ages_of(&update, &lock(own, "1")).unwrap();
                    assert_eq!(restored, expected);
                }
            }
        }
    }

    #[test]
    fn a_date_next_to_a_duration_says_nothing() {
        let same = |a: &str, b: &str| is_same_age(&lock(a, "1"), &lock(b, "2"));
        let other_date = SPAN.replace("0001-01-01", "2026-01-08");
        assert!(same(SPAN, &other_date));
        assert!(same("", ""));
        assert!(!same(SPAN, &SPAN.replace("P7D", "P8D")));
        assert!(!same(SPAN, ""));
        let absolute = "[options]\nexclude-newer = \"2026-01-08T00:00:00Z\"\n\n";
        assert!(!same(absolute, &absolute.replace("2026", "2025")));
        let package = "[options]\n\n[options.exclude-newer-package]\ndemo = { timestamp = \"2026-01-08T00:00:00Z\", span = \"P1D\" }\n\n";
        assert!(same(package, &package.replace("2026", "2025")));
        assert!(!same(package, &package.replace("P1D", "P2D")));
        assert!(!same("", package));
        assert!(!same(package, ""));
        // Not every version of uv lists a package that is not locked.
        assert!(same("", &package.replace("demo", "other")));
    }

    fn project(dir: &Path, text: &str) -> ProjectLock {
        std::fs::write(dir.join("pyproject.toml"), "").unwrap();
        std::fs::write(dir.join("uv.lock"), text).unwrap();
        ProjectLock {
            provider: "uv",
            manifest: dir.join("pyproject.toml"),
            lockfile: dir.join("uv.lock"),
            age_exclude: Default::default(),
            fixes: Default::default(),
            cutoff: Some(date(CUTOFF)),
            security: None,
            limits: Default::default(),
            selected: vec![],
            within_major: false,
            majors: None,
            raised: None,
            command: DepsCommand {
                program: "uv".into(),
                args: vec!["lock".into(), "--upgrade".into()],
                env: Default::default(),
                env_remove: Default::default(),
                cwd: None,
                description: String::new(),
                inline: false,
            },
        }
    }

    /// Updates a project whose lockfile is `before` to `version`. uv records `own` for
    /// its settings, and accepts a lockfile that has what `accepts` says. Returns the
    /// arguments of the update too.
    async fn update(
        before: &str,
        version: &str,
        own: Result<&str>,
        accepts: impl Fn(&str) -> bool,
    ) -> (String, String) {
        let root = tempfile::tempdir().unwrap();
        let project = project(root.path(), before);
        let args = RefCell::new(String::new());
        let execute = |cmd: &DepsCommand| {
            args.replace(cmd.args.join(" "));
            let flag = cmd.args.iter().find_map(|a| a.split_once("newer="));
            let options = match flag {
                Some((_, date)) => format!("[options]\nexclude-newer = \"{date}\"\n\n"),
                None => SPAN.replace("P7D", "P10000D"),
            };
            Ok(std::fs::write(&project.lockfile, lock(&options, version))?)
        };
        let uv_lock = |dir: &Path, args: &[&str]| {
            if dir == root.path() {
                assert_eq!(args, ["--check"]);
                let text = std::fs::read_to_string(&project.lockfile)?;
                return match accepts(&text) {
                    true => Ok(()),
                    false => bail!("needs to be updated"),
                };
            }
            assert!(args.is_empty());
            // The lockfile of the project is not touched to ask.
            assert_eq!(std::fs::read_to_string(&project.lockfile)?, before);
            match &own {
                Ok(own) => Ok(std::fs::write(
                    dir.join("uv.lock"),
                    format!("version = 1\n\n{own}[[package]]\nname = \"mise-release-age\"\n"),
                )?),
                Err(err) => bail!("{err}"),
            }
        };
        let result = project.update_uv_project(&project.command, execute, uv_lock);
        result.await.unwrap();
        let text = std::fs::read_to_string(&project.lockfile).unwrap();
        (text, args.into_inner())
    }

    #[tokio::test]
    async fn an_update_leaves_the_cutoffs_of_the_project() {
        let flag = format!("lock --upgrade --exclude-newer={CUTOFF}");
        let young = &SPAN.replace("P7D", "P1D");
        let other_date = &young.replace("0001-01-01", "2026-01-14");
        let absolute = "[options]\nexclude-newer = \"2025-12-01T00:00:00Z\"\n\n";
        let later = "[options]\nexclude-newer = \"2098-01-01T00:00:00Z\"\n\n";
        for (before, own, after) in [
            (young.as_str(), young.as_str(), young.as_str()),
            ("", "", ""),
            // The lockfile of an earlier update has mise's cutoff.
            (absolute, young, young),
            (absolute, "", ""),
            (absolute, later, later),
            // The date that is there stays.
            (other_date, young, other_date),
        ] {
            for version in ["1", "2"] {
                assert_eq!(
                    update(&lock(before, "1"), version, Ok(own), |_| true).await,
                    (lock(after, version), flag.clone()),
                    "{before} {own}"
                );
            }
        }
        // uv has the stricter age already, and records it itself.
        let strict = &SPAN.replace("P7D", "P10000D");
        assert_eq!(
            update(&lock(strict, "1"), "2", Ok(strict), |_| false).await,
            (lock(strict, "2"), "lock --upgrade".to_string())
        );
    }

    #[tokio::test]
    async fn a_package_that_is_not_locked_is_listed_when_uv_wants_that() {
        let more = "[options]\n\n[options.exclude-newer-package]\nextra = false\n\n";
        let (text, _) = update(&lock("", "1"), "2", Ok(more), |_| true).await;
        assert_eq!(text, lock("", "2"));
        let (text, _) = update(&lock("", "1"), "2", Ok(more), |t| t.contains("extra")).await;
        assert_eq!(text, lock(more, "2"));
    }

    #[tokio::test]
    async fn an_update_stays_when_uv_does_not_say_what_the_project_has() {
        // What the lockfile recorded can be of mise, and says nothing of the project.
        let old = "[options]\nexclude-newer = \"2020-01-01T00:00:00Z\"\n\n";
        let mise = format!("[options]\nexclude-newer = \"{CUTOFF}\"\n\n");
        let flag = format!("lock --upgrade --exclude-newer={CUTOFF}");
        let result = update(&lock(old, "1"), "2", Err(err!("no Python")), |_| true).await;
        assert_eq!(result, (lock(&mise, "2"), flag));
    }

    #[test]
    fn an_empty_project_has_the_settings_about_ages_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = &temp.path().join("app");
        std::fs::create_dir(root).unwrap();
        let write = |path: &str, text: &str| std::fs::write(temp.path().join(path), text).unwrap();
        let files = || -> BTreeMap<_, toml::Table> {
            let files = empty_project(root).unwrap().into_iter();
            let files = files.filter(|(name, _)| name.ends_with(".toml"));
            files
                .map(|(n, t)| (n, toml::from_str(&t).unwrap()))
                .collect()
        };
        let table = |text: &str| toml::from_str::<toml::Table>(text).unwrap();
        let project = "[project]\nname = \"mise-release-age\"\nversion = \"0\"\n";
        write("pyproject.toml", "[tool.uv]\nexclude-newer = \"1 day\"\n");
        write("app/pyproject.toml", "[project]\nname = \"app\"\n");
        write("app/.python-version", "3.12\n");
        // uv goes up to the first directory with settings.
        let found = files();
        let parent = table(&format!("{project}[tool.uv]\nexclude-newer = \"1 day\"\n"));
        assert_eq!(found["pyproject.toml"], parent);
        let python = (".python-version", "3.12\n".to_string());
        assert!(empty_project(root).unwrap().contains(&python));
        write(
            "app/pyproject.toml",
            "[project]\nname = \"app\"\nrequires-python = \">=3.9\"\ndependencies = [\"demo\"]\n[tool.uv]\npackage = true\nexclude-newer-package = { demo = false }\n[tool.uv.workspace]\nmembers = [\"a\"]\n",
        );
        let own = format!(
            "{project}requires-python = \">=3.9\"\n[tool.uv.exclude-newer-package]\ndemo = false\n"
        );
        let found = files();
        assert_eq!(found["pyproject.toml"], table(&own));
        assert!(!found.contains_key("uv.toml"));
        // uv.toml takes the place of the table.
        write(
            "app/uv.toml",
            "index-url = \"https://user:secret@example.com\"\nexclude-newer = \"2 days\"\n",
        );
        let found = files();
        assert_eq!(found["uv.toml"], table("exclude-newer = \"2 days\""));
        let empty = format!("{project}requires-python = \">=3.9\"\n[tool.uv]\n");
        assert_eq!(found["pyproject.toml"], table(&empty));
    }
}
