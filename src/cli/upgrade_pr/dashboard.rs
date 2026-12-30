//! The dependency dashboard: one issue that says, for each `[upgrade_prs]`
//! group, what is open, what waits for its release age, what someone closed and
//! what failed.
//!
//! The open pull requests are read from the service each time. The rest is what the
//! last run of a group found, which a run of other groups has to keep, so the
//! issue holds it as JSON in a hidden line and the text is written from that.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use itertools::Itertools;
use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};

use super::BODY_LIMIT;
use super::forge::Forge;

/// Starts the issue that is the dashboard of the pull requests into `base`.
/// Each base has its own: what one run found says nothing about another base.
fn marker(base: &str) -> String {
    format!("<!-- mise dashboard for {} -->", urlencoding::encode(base))
}
const TITLE: &str = "Dependency dashboard";
/// Starts the line that holds what the runs found.
const STATE: &str = "<!-- mise dashboard state: ";
const STATE_END: &str = " -->";

/// A release that is too young for its group, or that has no build yet for a
/// platform the lockfile has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::cli) struct Waiting {
    pub name: String,
    pub version: String,
    /// Whose package it is, since two providers can have one of the same name.
    /// None for a tool of mise's.
    pub provider: Option<String>,
    /// The locked platforms it has no build for. None for one that is too young.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub platforms: BTreeSet<String>,
}

/// What the last run of a group found.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::cli) struct Status {
    pub waiting: Vec<Waiting>,
    /// How many more wait than `waiting` has room for.
    pub more_waiting: usize,
    /// The pull requests someone closed that keep another from being opened.
    pub closed: Vec<u64>,
    pub failed: bool,
    /// A branch of the group has commits of someone else or of another group,
    /// so the run skipped it.
    pub left_alone: bool,
    /// The run skipped a branch it had updates for, and with it the look for
    /// which tools wait and what is closed.
    pub skipped: bool,
    /// The providers for which the run could not find out what waits.
    pub unchecked: BTreeSet<String>,
    /// The run for the group did not say what it found.
    pub unknown: bool,
    /// The group had open pull requests after its last run. When they are gone,
    /// only the next run can say whether their updates landed.
    pub had_open: bool,
    /// The CI run that failed.
    pub run: Option<u64>,
    /// The group's `bump_when`, while it is false.
    pub bump_when: Option<String>,
}

impl Status {
    /// Keeps what `before` found and this run did not look at.
    fn keep(&mut self, before: &Status) {
        if self.unknown {
            self.bump_when.clone_from(&before.bump_when);
        }
        let nothing = self.failed || self.unknown;
        let kept = before.waiting.iter().filter(|old| {
            let missed = match &old.provider {
                Some(provider) => self.unchecked.contains(provider),
                None => self.skipped,
            };
            let found = |new: &Waiting| new.provider == old.provider && new.name == old.name;
            (nothing || missed) && !self.waiting.iter().any(found)
        });
        let kept = kept.cloned().collect_vec();
        self.wait(kept);
        if nothing || self.skipped || !self.unchecked.is_empty() {
            // The ones without a name may be among those this run named.
            let known = before.waiting.len() + before.more_waiting;
            let more = known.saturating_sub(self.waiting.len());
            self.more_waiting = self.more_waiting.max(more.min(before.more_waiting));
        }
        if nothing || self.skipped {
            self.closed.extend(&before.closed);
            self.closed.sort_unstable();
            self.closed.dedup();
        }
    }

    fn waits(&self) -> bool {
        !self.waiting.is_empty() || self.more_waiting > 0
    }

    /// Adds what waits, each release once.
    pub(in crate::cli) fn wait(&mut self, waiting: Vec<Waiting>) {
        for release in waiting {
            if !self.waiting.contains(&release) {
                self.waiting.push(release);
            }
        }
    }
}

type Statuses = BTreeMap<String, Status>;

/// The releases of tools held back since [`collect_held`], while someone asks.
static HELD: Mutex<Option<Vec<Waiting>>> = Mutex::new(None);

/// Starts to collect what [`note_held`] is told.
pub(in crate::cli) fn collect_held() {
    *HELD.lock().unwrap() = Some(vec![]);
}

/// What was held back since [`collect_held`].
pub(in crate::cli) fn take_held() -> Vec<Waiting> {
    HELD.lock().unwrap().take().unwrap_or_default()
}

/// Notes that a tool's release waits for its release age.
pub(in crate::cli) fn note_held(name: &str, version: &str) {
    if let Some(held) = HELD.lock().unwrap().as_mut() {
        held.push(Waiting {
            name: name.into(),
            version: version.into(),
            provider: None,
            platforms: BTreeSet::new(),
        });
    }
}

/// Notes that a tool's release waits for builds for `platforms`.
pub(in crate::cli) fn note_missing_builds(name: &str, version: &str, platforms: BTreeSet<String>) {
    if let Some(held) = HELD.lock().unwrap().as_mut() {
        held.push(Waiting {
            name: name.into(),
            version: version.into(),
            provider: None,
            platforms,
        });
    }
}

/// The repository and the branch a dashboard is for.
pub(in crate::cli) struct Target {
    repo: Box<dyn Forge>,
    base: String,
}

impl Target {
    /// The checkout's remote, and `base` or else its current branch.
    pub(in crate::cli) fn find(base: Option<&str>) -> Result<Self> {
        let (_, repo, base) = super::remote_repo(base, "the dependency dashboard")?;
        Ok(Self { repo, base })
    }
}

/// Writes the dashboard issue, or opens it. `groups` are all the project's, in
/// order, `owner` says which one a branch belongs to, and `found` is what this
/// run found for those it covered. Only warns when it cannot: the pull
/// requests are what the run is for.
pub(in crate::cli) async fn publish(
    target: Result<Target>,
    groups: &[String],
    owner: impl Fn(&str) -> Option<String>,
    mut found: BTreeMap<String, Status>,
) {
    let publish = async {
        let Target { repo, base } = target?;
        let mut open: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for (number, branch) in repo.open_mise_pulls(&base).await? {
            if let Some(group) = owner(&branch) {
                open.entry(group).or_default().push(number);
            }
        }
        for numbers in open.values_mut() {
            numbers.sort_unstable();
        }
        let run = repo.ci_run();
        for status in found.values_mut().filter(|status| status.failed) {
            status.run = run;
        }
        let runs = repo.ci_runs_page();
        let places = Places {
            runs: &runs,
            reference: &|number| repo.reference(number),
        };
        let now = repo.dashboard(&marker(&base)).await?;
        let text = now.as_ref().map_or("", |(_, text)| text);
        let body = repo.harmless(&body(text, &base, groups, &open, found, &places)?);
        match &now {
            // GitHub can send the text back with other line ends.
            Some((_, text)) if text.replace("\r\n", "\n").trim_end() == body.trim_end() => Ok(()),
            Some((number, _)) => repo.edit_issue(*number, &body).await,
            None => repo.open_issue(TITLE, &body).await,
        }
    };
    if let Err(err) = publish.await {
        warn!(
            "could not update the dependency dashboard, which needs a token with write access to Issues: {err:#}"
        );
    }
}

/// What the runs before this one found, as `body` holds it. Nothing if someone
/// changed it into something else: the next runs find it again.
fn statuses(body: &str) -> Statuses {
    body.lines()
        .find_map(|line| line.trim_end().strip_prefix(STATE)?.strip_suffix(STATE_END))
        .and_then(|state| serde_json::from_str(state).ok())
        .unwrap_or_default()
}

/// How the issue points to other pages of the service.
struct Places<'a> {
    /// The address that the id of a CI run follows.
    runs: &'a str,
    /// The number of a pull request as a link.
    reference: &'a dyn Fn(u64) -> String,
}

/// The issue's text. `now` is the text it has, `groups` every group in the
/// order it is written, `open` the open pull requests by group, and `found`
/// what this run found for the groups it covered.
fn body(
    now: &str,
    base: &str,
    groups: &[String],
    open: &BTreeMap<String, Vec<u64>>,
    found: Statuses,
    places: &Places<'_>,
) -> Result<String> {
    let mut statuses = statuses(now);
    for (name, mut status) in found {
        if let Some(before) = statuses.get(&name) {
            status.keep(before);
        }
        statuses.insert(name, status);
    }
    statuses.retain(|name, _| groups.contains(name));
    for (name, status) in &mut statuses {
        // One that was reopened is listed as open.
        let open = open.get(name).map_or(&[][..], Vec::as_slice);
        status.closed.retain(|number| !open.contains(number));
        status.had_open |= !open.is_empty();
    }
    // As much of what waits as there is room for.
    for limit in [100, 10, 0] {
        let body = render(base, groups, open, &statuses, limit, places)?;
        if body.len() <= BODY_LIMIT {
            return Ok(body);
        }
    }
    bail!(
        "the dashboard of {} groups does not fit in an issue",
        groups.len()
    )
}

fn render(
    base: &str,
    groups: &[String],
    open: &BTreeMap<String, Vec<u64>>,
    statuses: &Statuses,
    limit: usize,
    places: &Places<'_>,
) -> Result<String> {
    let mut body = format!(
        "{}\nThe update pull requests of each `[upgrade_prs]` group into {}. Runs of `mise upgrade --pr` rewrite this issue.\n",
        marker(base),
        code(base)
    );
    let numbers = |numbers: &[u64]| numbers.iter().map(|n| (places.reference)(*n)).join(", ");
    let mut kept = Statuses::new();
    for name in groups {
        body.push_str(&format!("\n### {name}\n\n"));
        let open = open.get(name).map_or(&[][..], Vec::as_slice);
        if !open.is_empty() {
            body.push_str(&format!("- Open: {}\n", numbers(open)));
        }
        let Some(status) = statuses.get(name) else {
            if open.is_empty() {
                body.push_str("No run has covered this group yet.\n");
            }
            continue;
        };
        if status.failed {
            let log = match status.run {
                Some(id) => format!("[Its log]({}/{id}) says why.", places.runs),
                None => "The output of that run says why.".to_string(),
            };
            body.push_str(&format!("- The last run failed. {log}\n"));
        }
        if status.left_alone {
            body.push_str(
                "- A branch has commits that this group did not make, so the last run left it alone.\n",
            );
        }
        if status.unknown || !status.unchecked.is_empty() {
            body.push_str(
                "- The last run could not check everything that waits for its release age.\n",
            );
        }
        if status.waits() {
            let mut young = vec![];
            let mut unbuilt: BTreeMap<_, Vec<String>> = BTreeMap::new();
            for w in status.waiting.iter().take(limit) {
                let release = format!("{} {}", code(&w.name), code(&w.version));
                match w.platforms.is_empty() {
                    true => young.push(release),
                    false => unbuilt.entry(&w.platforms).or_default().push(release),
                }
            }
            let more = status.more_waiting + status.waiting.len().saturating_sub(limit);
            if !young.is_empty() {
                body.push_str(&format!(
                    "- Waiting for the minimum release age: {}\n",
                    young.join(", ")
                ));
            }
            for (platforms, releases) in unbuilt {
                body.push_str(&format!(
                    "- Waiting for a build for {}: {}\n",
                    platforms.iter().map(|platform| code(platform)).join(", "),
                    releases.join(", ")
                ));
            }
            // They can wait for either.
            if more > 0 {
                body.push_str(&format!("- Also waiting: {more} more\n"));
            }
        }
        if let Some(condition) = &status.bump_when {
            // `code` would drop the comparison signs. In a code span they are
            // text, and the condition stays on this line.
            let condition = condition.split_whitespace().join(" ").replace('`', "'");
            body.push_str(&format!(
                "- Not updated past its requirements until `{condition}`\n"
            ));
        }
        if !status.closed.is_empty() {
            body.push_str(&format!(
                "- Closed, so not opened again until a newer version: {}. Reopen one to take its updates.\n",
                numbers(&status.closed)
            ));
        }
        if open.is_empty()
            && !status.failed
            && !status.left_alone
            && !status.unknown
            && status.unchecked.is_empty()
            && !status.waits()
            && status.closed.is_empty()
            && status.bump_when.is_none()
        {
            body.push_str(match status.had_open {
                true => {
                    "Nothing is open. The next run of this group says whether it is up to date.\n"
                }
                false => "Up to date.\n",
            });
        }
        let mut status = status.clone();
        status.more_waiting += status.waiting.len().saturating_sub(limit);
        status.waiting.truncate(limit);
        kept.insert(name.clone(), status);
    }
    // JSON can write these characters as escapes, and without a `>` nothing in
    // it ends the comment.
    let state = serde_json::to_string(&kept)?
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    body.push_str(&format!("\n{STATE}{state}{STATE_END}\n"));
    Ok(body)
}

/// `text`, which a registry may have written, as code: GitHub links nothing in
/// it.
fn code(text: &str) -> String {
    let text: String = text
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '`' | '<' | '>'))
        .collect();
    format!("`{text}`")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn waiting(name: &str, version: &str) -> Status {
        Status {
            waiting: vec![Waiting {
                name: name.into(),
                version: version.into(),
                provider: Some("npm".into()),
                platforms: BTreeSet::new(),
            }],
            ..Default::default()
        }
    }

    fn write(
        now: &str,
        groups: &[String],
        open: &BTreeMap<String, Vec<u64>>,
        found: Statuses,
    ) -> Result<String> {
        body(
            now,
            "main",
            groups,
            open,
            found,
            &Places {
                runs: "https://github.com/o/r/actions/runs",
                reference: &|number| format!("#{number}"),
            },
        )
    }

    fn section<'a>(body: &'a str, name: &str) -> &'a str {
        let (_, rest) = body.split_once(&format!("### {name}\n\n")).unwrap();
        rest.split("\n\n").next().unwrap().trim_end()
    }

    #[test]
    fn a_run_forgets_only_what_it_looked_at() {
        let groups = names(&["all"]);
        let open = BTreeMap::new();
        let wait = |name: &str, version: &str, provider: &str| Waiting {
            name: name.into(),
            version: version.into(),
            provider: (provider != "tool").then(|| provider.into()),
            platforms: BTreeSet::new(),
        };
        // A tool and packages with one name.
        let before = Status {
            waiting: vec![
                wait("buf", "1.1", "tool"),
                wait("buf", "2.1", "npm"),
                wait("buf", "3.1", "uv"),
            ],
            closed: vec![4],
            ..Default::default()
        };
        let before = write("", &groups, &open, [("all".into(), before)].into()).unwrap();
        let after = |status: Status| {
            let body = write(&before, &groups, &open, [("all".into(), status)].into());
            section(&body.unwrap(), "all").to_string()
        };
        let skipped = after(Status {
            left_alone: true,
            skipped: true,
            waiting: vec![wait("buf", "2.2", "npm")],
            closed: vec![6],
            ..Default::default()
        });
        assert_eq!(
            skipped,
            "- A branch has commits that this group did not make, so the last run left it alone.\n\
            - Waiting for the minimum release age: `buf` `2.2`, `buf` `1.1`\n\
            - Closed, so not opened again until a newer version: #4, #6. Reopen one to take its updates."
        );
        let unchecked = after(Status {
            unchecked: ["uv".to_string()].into(),
            waiting: vec![wait("buf", "2.2", "npm")],
            ..Default::default()
        });
        assert!(unchecked.ends_with("age: `buf` `2.2`, `buf` `3.1`"));
        for status in [
            Status {
                failed: true,
                ..Default::default()
            },
            Status {
                unknown: true,
                ..Default::default()
            },
        ] {
            let after = after(status);
            assert!(after.contains("age: `buf` `1.1`, `buf` `2.1`, `buf` `3.1`\n"));
            assert!(after.contains("#4."));
        }
        // An old branch that only waits to be removed hides nothing.
        let stale = after(Status {
            left_alone: true,
            ..Default::default()
        });
        assert!(!stale.contains("buf") && !stale.contains("#4"));
        assert_eq!(after(Status::default()), "Up to date.");
    }

    #[test]
    fn says_what_a_bump_waits_for() {
        let groups = names(&["rattler"]);
        let open = BTreeMap::new();
        let condition = "semver(rust_version, \">1.97\")";
        let write = |now: &str, status: Status| {
            write(now, &groups, &open, [("rattler".into(), status)].into()).unwrap()
        };
        let held = write(
            "",
            Status {
                bump_when: Some(condition.into()),
                ..Default::default()
            },
        );
        let line = format!("- Not updated past its requirements until `{condition}`");
        assert_eq!(section(&held, "rattler"), line);
        // A run that said nothing does not lift it, and one that did does.
        let unknown = Status {
            unknown: true,
            ..Default::default()
        };
        assert!(section(&write(&held, unknown), "rattler").contains(&line));
        let lifted = write(&held, Status::default());
        assert_eq!(section(&lifted, "rattler"), "Up to date.");
    }

    #[test]
    fn a_pull_request_that_is_gone_may_not_have_landed() {
        let groups = names(&["tools"]);
        let found = || Statuses::from([("tools".into(), Status::default())]);
        let open = BTreeMap::from([("tools".to_string(), vec![7])]);
        let body = write("", &groups, &open, found()).unwrap();
        let body = write(&body, &groups, &BTreeMap::new(), Statuses::new()).unwrap();
        assert!(section(&body, "tools").starts_with("Nothing is open."));
        let body = write(&body, &groups, &BTreeMap::new(), found()).unwrap();
        assert_eq!(section(&body, "tools"), "Up to date.");
    }

    #[test]
    fn each_base_has_its_own_marker() {
        assert_eq!(
            marker("release/1"),
            "<!-- mise dashboard for release%2F1 -->"
        );
        assert_eq!(marker("a-->b").matches("-->").count(), 1);
    }

    #[test]
    fn repeating_a_failed_run_counts_nothing_twice() {
        let groups = names(&["all"]);
        let open = BTreeMap::new();
        let status = |count: usize| Status {
            failed: true,
            waiting: (0..count)
                .flat_map(|i| waiting(&format!("p{i}"), "1.0").waiting)
                .collect(),
            ..Default::default()
        };
        let mut body = String::new();
        // The last one stopped before it found any.
        for count in [150, 150, 150, 0] {
            body = write(
                &body,
                &groups,
                &open,
                [("all".into(), status(count))].into(),
            )
            .unwrap();
            assert!(
                section(&body, "all").contains("- Also waiting: 50 more"),
                "{body}"
            );
        }
    }

    #[test]
    fn a_count_alone_still_waits() {
        let groups = names(&["tools"]);
        let open = BTreeMap::new();
        let found = [("tools".into(), waiting("node", "26.0.0"))].into();
        // What a dashboard without room for any names keeps.
        let places = Places {
            runs: "",
            reference: &|number| format!("#{number}"),
        };
        let short = render("main", &groups, &open, &found, 0, &places).unwrap();
        let expected = "- Also waiting: 1 more";
        assert_eq!(section(&short, "tools"), expected);
        let next = write(&short, &groups, &open, Statuses::new()).unwrap();
        assert_eq!(section(&next, "tools"), expected);
    }

    #[test]
    fn a_release_without_a_build_waits_for_it() {
        let groups = names(&["tools"]);
        let open = BTreeMap::new();
        let mut status = waiting("node", "26.0.0");
        for (name, platforms) in [
            ("lychee", &["macos-arm64"][..]),
            ("jq", &["macos-arm64"]),
            ("fd", &["linux-arm64", "macos-arm64"]),
        ] {
            status.waiting.push(Waiting {
                name: name.into(),
                version: "2.0".into(),
                provider: None,
                platforms: platforms.iter().map(|p| p.to_string()).collect(),
            });
        }
        let body = write("", &groups, &open, [("tools".into(), status)].into()).unwrap();
        assert_eq!(
            section(&body, "tools"),
            "- Waiting for the minimum release age: `node` `26.0.0`\n\
            - Waiting for a build for `linux-arm64`, `macos-arm64`: `fd` `2.0`\n\
            - Waiting for a build for `macos-arm64`: `lychee` `2.0`, `jq` `2.0`"
        );
        // It outlives a run of other groups.
        assert_eq!(write(&body, &groups, &open, Statuses::new()).unwrap(), body);
    }

    #[test]
    fn a_run_keeps_what_others_found() {
        let groups = names(&["tools", "cargo", "npm"]);
        let first = Statuses::from([
            ("tools".into(), waiting("node", "26.0.0")),
            (
                "cargo".into(),
                Status {
                    closed: vec![4, 5],
                    failed: true,
                    run: Some(1),
                    ..Default::default()
                },
            ),
        ]);
        let open = BTreeMap::from([("tools".to_string(), vec![7])]);
        let body1 = write("", &groups, &open, first).unwrap();
        assert!(body1.starts_with("<!-- mise dashboard for main -->\n"));
        assert_eq!(
            section(&body1, "tools"),
            "- Open: #7\n- Waiting for the minimum release age: `node` `26.0.0`"
        );
        assert_eq!(
            section(&body1, "cargo"),
            "- The last run failed. [Its log](https://github.com/o/r/actions/runs/1) says why.\n- Closed, so not opened again until a newer version: #4, #5. Reopen one to take its updates."
        );
        assert_eq!(section(&body1, "npm"), "No run has covered this group yet.");

        // A run of tools alone, after someone reopened #4. GitHub can send the
        // text back with CRLF line ends.
        let open = BTreeMap::from([("cargo".to_string(), vec![4])]);
        let found = Statuses::from([("tools".into(), Status::default())]);
        let body2 = write(&body1.replace('\n', "\r\n"), &groups, &open, found).unwrap();
        assert_eq!(section(&body2, "tools"), "Up to date.");
        assert!(section(&body2, "cargo").contains("- Open: #4\n"));
        assert!(section(&body2, "cargo").contains("version: #5."));
        // Nothing new changes nothing.
        assert_eq!(
            write(&body2, &groups, &open, Statuses::new()).unwrap(),
            body2
        );

        // A group the project no longer has goes.
        let body3 = write(&body2, &names(&["tools"]), &open, Statuses::new()).unwrap();
        assert!(!body3.contains("cargo"));
    }

    #[test]
    fn names_and_versions_cannot_write_markdown() {
        let bad = "`@jdx` #1 --> <!-- x -->\n- [x] ";
        let groups = names(&["tools"]);
        let found = Statuses::from([("tools".into(), waiting(bad, bad))]);
        let text = write("", &groups, &BTreeMap::new(), found.clone()).unwrap();
        // Its marker and the line with the state are the only comments.
        assert_eq!(text.matches("<!--").count(), 2);
        assert_eq!(text.matches("-->").count(), 2);
        assert!(!text.lines().any(|line| line.starts_with("- [x]")));
        assert_eq!(statuses(&text), found);
    }

    #[test]
    fn a_broken_state_starts_over() {
        for state in ["", "<!-- mise dashboard state: {oops -->", "text"] {
            assert_eq!(statuses(state), Statuses::new());
        }
    }

    #[test]
    fn long_lists_are_cut_to_fit() {
        let groups = (0..60).map(|i| format!("g{i}")).collect_vec();
        let long = Status {
            waiting: (0..500)
                .map(|i| Waiting {
                    name: format!("package-{i}"),
                    version: "1.0.0".into(),
                    provider: Some("npm".into()),
                    platforms: BTreeSet::new(),
                })
                .collect(),
            ..Default::default()
        };
        let found = groups.iter().map(|g| (g.clone(), long.clone())).collect();
        let text = write("", &groups, &BTreeMap::new(), found).unwrap();
        assert!(text.len() <= BODY_LIMIT);
        assert!(text.contains("490 more"));
        assert!(text.contains("### g59\n"));
        // The count outlives another run.
        assert_eq!(
            write(&text, &groups, &BTreeMap::new(), Statuses::new()).unwrap(),
            text
        );
    }
}
