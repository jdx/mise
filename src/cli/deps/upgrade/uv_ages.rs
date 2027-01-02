//! The release age that a uv project has of its own, next to mise's.
//!
//! uv writes the cutoff it resolved with to uv.lock, and `uv lock --check` and
//! `uv sync --locked` refuse a lockfile whose cutoffs are not the ones the project
//! configures. A cutoff that mise passes is never that. So mise has uv lock the
//! project without one, which shows what uv records for it, wherever that is
//! configured. The update goes by the stricter of the two, and what uv recorded for
//! the project takes the place of mise's cutoff after it.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::Range;

use jdx_err::{Result, bail, err};
use jiff::{Span, Timestamp, tz::TimeZone};
use serde::Deserialize;
use toml_edit::DocumentMut;

use super::{DepsCommand, ProjectLock};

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
    fn new(lock: &str, cutoff: Timestamp, now: Timestamp) -> Result<Self> {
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

impl ProjectLock {
    /// Runs `cmd`, an update with uv, and leaves uv.lock as the project's own
    /// configuration has it. `relock` runs `uv lock`, which
    /// updates nothing, with some more arguments.
    pub(super) async fn update_uv_project(
        &self,
        cmd: &DepsCommand,
        execute: impl Fn(&DepsCommand) -> Result<()>,
        relock: impl Fn(&[&str]) -> Result<()>,
    ) -> Result<()> {
        let (own, ages) = self.uv_ages(&relock)?;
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
            && let Err(err) = self.restore_ages(own, &relock)
        {
            warn!("`uv lock --check` may not accept the updated uv.lock: {err:#}");
        }
        Ok(())
    }

    /// The lockfile uv writes for the project without an update, and the cutoffs an
    /// update goes by. uv.lock stays as it is.
    pub(super) fn uv_ages(&self, relock: impl Fn(&[&str]) -> Result<()>) -> Result<(String, Ages)> {
        let before = std::fs::read_to_string(&self.lockfile)?;
        let Some(cutoff) = self.cutoff else {
            return Ok((before, Ages::default()));
        };
        let own = self.ask_uv_ages(&before, &relock);
        self.check_files()?;
        if std::fs::read_to_string(&self.lockfile)? != before {
            crate::file::write_atomic(&self.lockfile, &before)?;
        }
        let own = match own {
            // Some versions of uv write another date next to the same duration each
            // time. That is no reason to change the file.
            Ok(own) if is_same_age(&before, &own) => before,
            Ok(own) => own,
            // A bump can require a fix that is too young for the project. What the
            // lockfile recorded is then the best there is.
            Err(err) => {
                debug!("uv cannot lock the project as it is: {err:#}");
                before
            }
        };
        let now = Timestamp::now();
        let ages = Ages::new(&own, cutoff, now).unwrap_or_else(|err| {
            debug!("could not read the release age in uv.lock: {err:#}");
            Ages::of_mise(cutoff, now)
        });
        Ok((own, ages))
    }

    /// What uv makes of `before`, the lockfile, with the cutoffs the project has now. It
    /// leaves something else in uv.lock.
    fn ask_uv_ages(&self, before: &str, relock: impl Fn(&[&str]) -> Result<()>) -> Result<String> {
        let ask = |text: &str, args: &[&str]| -> Result<String> {
            crate::file::write_atomic(&self.lockfile, text)?;
            relock(args)?;
            self.check_files()?;
            Ok(std::fs::read_to_string(&self.lockfile)?)
        };
        // uv takes a lockfile with an earlier date than the project's, and says nothing
        // of the difference. Without any, it has to write what the project has.
        let without = without_keys(before, &KEYS)?;
        let own = ask(&without, &[])?;
        if own != without {
            return Ok(own);
        }
        // So the project has no cutoff for every package. It can have some for single
        // ones, which uv only writes along with another change, such as a cutoff that
        // leaves nothing out.
        match ask(&without, &["--exclude-newer=2099-01-01T00:00:00Z"]) {
            Ok(own) => without_keys(&own, &KEYS[..2]),
            Err(err) => {
                debug!("could not ask uv for the cutoffs of single packages: {err:#}");
                Ok(without)
            }
        }
    }

    /// Has uv.lock record the cutoffs that it has in `own`, a lockfile of the same
    /// project, and asks uv whether it takes that.
    fn restore_ages(&self, mut own: String, relock: impl Fn(&[&str]) -> Result<()>) -> Result<()> {
        let resolved = std::fs::read_to_string(&self.lockfile)?;
        // uv records the cutoffs of locked packages only. When the update brought one
        // that the project has a cutoff for, the first answer shows that.
        for _ in 0..2 {
            let restored = with_ages_of(&resolved, &own)?;
            crate::file::write_atomic(&self.lockfile, &restored)?;
            let result = relock(&[]);
            self.check_files()?;
            let answer = std::fs::read_to_string(&self.lockfile)?;
            if answer == restored {
                return result;
            }
            // It may have moved versions.
            crate::file::write_atomic(&self.lockfile, &restored)?;
            result?;
            own = answer;
        }
        bail!("uv wants to change more than its release age")
    }
}

/// `lock` with the release age that `own` records. uv writes both, so the text of
/// its options can be copied, which leaves no difference in how they are written.
fn with_ages_of(lock: &str, own: &str) -> Result<String> {
    let options = own[options(own)].replace("\r\n", "\n");
    let range = self::options(lock);
    let mut restored = lock.to_string();
    restored.replace_range(range, &options);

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
        return Err(err!("its other options differ from those of the project"));
    }
    Ok(restored)
}

/// `lock` without `keys` in its options, as uv writes it for a project without them.
fn without_keys(lock: &str, keys: &[&str]) -> Result<String> {
    let mut doc: DocumentMut = lock.parse()?;
    if let Some(options) = doc.get_mut("options").and_then(|o| o.as_table_like_mut()) {
        for key in keys {
            options.remove(key);
        }
        if options.is_empty() {
            doc.remove("options");
        }
    }
    Ok(doc.to_string())
}

/// Whether two lockfiles record the same release age. A date next to a duration
/// does not count.
fn is_same_age(a: &str, b: &str) -> bool {
    let ages = |lock: &str| -> Option<toml::Table> {
        let lock: toml::Table = toml::from_str(lock).ok()?;
        let mut ages = lock.get("options").and_then(toml::Value::as_table).cloned();
        let ages = ages.get_or_insert_default();
        ages.retain(|key, _| KEYS.contains(&key));
        if ages.contains_key("exclude-newer-span") {
            ages.remove("exclude-newer");
        }
        let packages = ages.get_mut("exclude-newer-package");
        for (_, package) in packages
            .and_then(|p| p.as_table_mut())
            .into_iter()
            .flatten()
        {
            if let Some(package) = package.as_table_mut()
                && package.contains_key("span")
            {
                package.remove("timestamp");
            }
        }
        Some(ages.clone())
    };
    ages(a).is_some_and(|a| Some(a) == ages(b))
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
    use std::path::Path;

    use super::*;

    const NOW: &str = "2026-01-15T12:00:00Z";
    /// Seven days before.
    const CUTOFF: &str = "2026-01-08T12:00:00Z";

    /// What uv records when it is asked for the cutoffs of single packages, and there
    /// are none.
    const FAR: &str = "[options]\nexclude-newer = \"2099-01-01T00:00:00Z\"\n\n";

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
        // What else uv records is about how it resolved.
        let other = SPAN.replace("[options]\n", "[options]\nresolution-mode = \"lowest\"\n");
        assert!(with_ages_of(&lock(absolute, "2"), &lock(&other, "1")).is_err());
        let same = absolute.replace("[options]\n", "[options]\nresolution-mode = \"lowest\"\n");
        assert_eq!(
            with_ages_of(&lock(&same, "2"), &lock(&other, "1")).unwrap(),
            lock(&other, "2")
        );
    }

    #[test]
    fn a_lockfile_without_ages_is_like_one_of_a_project_without_any() {
        let package = "[options]\n\n[options.exclude-newer-package]\ndemo = false\n\n";
        for options in ["", SPAN, package] {
            assert_eq!(
                without_keys(&lock(options, "1"), &KEYS).unwrap(),
                lock("", "1"),
                "{options}"
            );
        }
        let mode = "[options]\nresolution-mode = \"lowest\"\n";
        let both = SPAN.replace("[options]\n", mode);
        assert_eq!(
            without_keys(&lock(&both, "1"), &KEYS).unwrap(),
            lock(&format!("{mode}\n"), "1")
        );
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
                cwd: None,
                description: String::new(),
                inline: false,
            },
        }
    }

    /// Updates a project whose lockfile is `before` to `version`. `relock` gives what
    /// uv makes of a lockfile by itself. Returns the arguments of the update too.
    async fn update(
        before: &str,
        version: &str,
        relock: impl Fn(&str) -> Result<String>,
    ) -> (String, String) {
        let dir = tempfile::tempdir().unwrap();
        let project = project(dir.path(), before);
        let args = RefCell::new(String::new());
        let execute = |cmd: &DepsCommand| {
            assert_eq!(std::fs::read_to_string(&project.lockfile)?, before);
            args.replace(cmd.args.join(" "));
            let flag = cmd.args.iter().find_map(|a| a.split_once("newer="));
            let options = match flag {
                Some((_, date)) => format!("[options]\nexclude-newer = \"{date}\"\n\n"),
                None => SPAN.replace("P7D", "P10000D"),
            };
            Ok(std::fs::write(&project.lockfile, lock(&options, version))?)
        };
        let relock = |args: &[&str]| {
            let text = std::fs::read_to_string(&project.lockfile)?;
            let text = match args {
                [] => relock(&text)?,
                _ => lock(FAR, "0"),
            };
            Ok(std::fs::write(&project.lockfile, text)?)
        };
        let result = project.update_uv_project(&project.command, execute, relock);
        result.await.unwrap();
        let text = std::fs::read_to_string(&project.lockfile).unwrap();
        (text, args.into_inner())
    }

    #[tokio::test]
    async fn an_update_leaves_the_cutoffs_of_the_project() {
        let flag = format!("lock --upgrade --exclude-newer={CUTOFF}");
        // uv leaves a lockfile alone that fits the project.
        let fits = |own: &'static str| {
            move |text: &str| match text.contains(own) && text.contains("options") != own.is_empty()
            {
                true => Ok(text.to_string()),
                false => Ok(lock(own, "0")),
            }
        };
        let young = SPAN.replace("P7D", "P1D").leak();
        assert_eq!(
            update(&lock(young, "1"), "2", fits(young)).await,
            (lock(young, "2"), flag.clone())
        );
        assert_eq!(
            update(&lock("", "1"), "2", fits("")).await,
            (lock("", "2"), flag.clone())
        );
        // Without a newer version nothing changes at all.
        assert_eq!(
            update(&lock("", "1"), "1", fits("")).await,
            (lock("", "1"), flag.clone())
        );
        // The lockfile of an earlier update has mise's cutoff.
        let absolute = "[options]\nexclude-newer = \"2025-12-01T00:00:00Z\"\n\n";
        assert_eq!(
            update(&lock(absolute, "1"), "2", fits(young)).await,
            (lock(young, "2"), flag.clone())
        );
        // uv would take that one as it is, when the project's own is later.
        let later = "[options]\nexclude-newer = \"2098-01-01T00:00:00Z\"\n\n";
        let takes_earlier = |text: &str| match text.contains("exclude-newer") {
            true => Ok(text.to_string()),
            false => Ok(lock(later, "0")),
        };
        assert_eq!(
            update(&lock(absolute, "1"), "2", takes_earlier).await,
            (lock(later, "2"), flag.clone())
        );
        // uv has the stricter age already, and records it itself.
        let strict = SPAN.replace("P7D", "P10000D").leak();
        assert_eq!(
            update(&lock(strict, "1"), "2", fits(strict)).await,
            (lock(strict, "2"), "lock --upgrade".to_string())
        );
    }

    #[test]
    fn a_project_can_have_cutoffs_for_single_packages_only() {
        let package = "[options.exclude-newer-package]\ndemo = false\n\n";
        let own = format!("[options]\n\n{package}");
        // uv takes a lockfile without them, and writes them with another change.
        for before in ["", &own, SPAN] {
            let before = lock(before, "1");
            let dir = tempfile::tempdir().unwrap();
            let project = project(dir.path(), &before);
            let relock = |args: &[&str]| {
                if let [cutoff] = args {
                    assert_eq!(*cutoff, "--exclude-newer=2099-01-01T00:00:00Z");
                    std::fs::write(&project.lockfile, lock(&format!("{FAR}{package}"), "0"))?;
                }
                Ok(())
            };
            let (found, ages) = project.uv_ages(relock).unwrap();
            assert!(is_same_age(&found, &lock(&own, "1")), "{found}");
            assert_eq!(ages.cutoff("demo"), None);
            assert_eq!(ages.cutoff("other"), project.cutoff);
            assert_eq!(std::fs::read_to_string(&project.lockfile).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn an_update_gets_the_cutoff_of_a_package_it_brings() {
        let more = "[options]\n\n[options.exclude-newer-package]\nextra = false\n\n";
        // uv records that only for the new version.
        let relock = |text: &str| {
            Ok(match (text.contains("\"2\""), text.contains("extra")) {
                (true, false) => lock(more, "3"),
                _ => text.to_string(),
            })
        };
        let (text, _) = update(&lock("", "1"), "2", relock).await;
        assert_eq!(text, lock(more, "2"));
    }

    #[tokio::test]
    async fn an_update_stays_when_uv_cannot_lock_the_project() {
        let (text, _) = update(&lock("", "1"), "2", |_| bail!("no solution")).await;
        assert_eq!(text, lock("", "2"));
    }
}
