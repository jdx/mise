//! The dependency dashboard: one issue that says, for each `[upgrade_prs]`
//! group, what is open, what waits for its release age, what someone closed and
//! what failed.
//!
//! The open pull requests are read from GitHub each time. The rest is what the
//! last run of a group found, which a run of other groups has to keep, so the
//! issue holds it as JSON in a hidden line and the text is written from that.

use std::collections::BTreeMap;
use std::sync::Mutex;

use eyre::{Result, bail};
use itertools::Itertools;
use serde::{Deserialize, Serialize};

use super::{BODY_LIMIT, GithubRepo};

/// Starts the issue that is the dashboard.
pub(super) const MARKER: &str = "<!-- mise dashboard -->";
const TITLE: &str = "Dependency dashboard";
/// Starts the line that holds what the runs found.
const STATE: &str = "<!-- mise dashboard state: ";
const STATE_END: &str = " -->";

/// A release that is too young for its group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::cli) struct Waiting {
    pub name: String,
    pub version: String,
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
    /// The GitHub Actions run that failed.
    pub run: Option<u64>,
}

impl Status {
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
        });
    }
}

/// The id of the GitHub Actions run this is, if it is one of `repo`'s.
fn run_id(repo: &GithubRepo) -> Option<u64> {
    let ours = format!("{}/{}", repo.owner, repo.name);
    let of = std::env::var("GITHUB_REPOSITORY").ok()?;
    if !of.eq_ignore_ascii_case(&ours) {
        return None;
    }
    std::env::var("GITHUB_RUN_ID").ok()?.parse().ok()
}

/// Writes the dashboard issue, or opens it. `groups` are all the project's, in
/// order, `owner` says which one a branch belongs to, and `found` is what this
/// run found for those it covered. Only warns when it cannot: the pull
/// requests are what the run is for.
pub(in crate::cli) async fn publish(
    base: Option<&str>,
    groups: &[String],
    owner: impl Fn(&str) -> Option<String>,
    mut found: BTreeMap<String, Status>,
) {
    let publish = async {
        let (_, repo, base) = super::remote_repo(base, "the dependency dashboard")?;
        let mut open: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for (number, branch) in repo.open_mise_pulls(&base).await? {
            if let Some(group) = owner(&branch) {
                open.entry(group).or_default().push(number);
            }
        }
        for numbers in open.values_mut() {
            numbers.sort_unstable();
        }
        let run = run_id(&repo);
        for status in found.values_mut().filter(|status| status.failed) {
            status.run = run;
        }
        let runs = format!(
            "https://{}/{}/{}/actions/runs",
            repo.host, repo.owner, repo.name
        );
        let now = repo.dashboard().await?;
        let text = now.as_ref().map_or("", |(_, text)| text);
        let body = body(text, groups, &open, found, &runs)?;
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

/// The issue's text. `now` is the text it has, `groups` every group in the
/// order it is written, `open` the open pull requests by group, and `found`
/// what this run found for the groups it covered. A run's page is under `runs`.
fn body(
    now: &str,
    groups: &[String],
    open: &BTreeMap<String, Vec<u64>>,
    found: Statuses,
    runs: &str,
) -> Result<String> {
    let mut statuses = statuses(now);
    statuses.extend(found);
    statuses.retain(|name, _| groups.contains(name));
    for (name, status) in &mut statuses {
        // One that was reopened is listed as open.
        let open = open.get(name).map_or(&[][..], Vec::as_slice);
        status.closed.retain(|number| !open.contains(number));
    }
    // As much of what waits as there is room for.
    for limit in [100, 10, 0] {
        let body = render(groups, open, &statuses, limit, runs)?;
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
    groups: &[String],
    open: &BTreeMap<String, Vec<u64>>,
    statuses: &Statuses,
    limit: usize,
    runs: &str,
) -> Result<String> {
    let mut body = format!(
        "{MARKER}\nThe update pull requests of each `[upgrade_prs]` group. Runs of `mise upgrade --pr` rewrite this issue.\n"
    );
    let numbers = |numbers: &[u64]| numbers.iter().map(|n| format!("#{n}")).join(", ");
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
                Some(id) => format!("[Its log]({runs}/{id}) says why."),
                None => "The output of that run says why.".to_string(),
            };
            body.push_str(&format!("- The last run failed. {log}\n"));
        }
        if !status.waiting.is_empty() {
            let shown = status.waiting.iter().take(limit);
            let shown = shown.map(|w| format!("{} {}", code(&w.name), code(&w.version)));
            let more = match status.more_waiting + status.waiting.len().saturating_sub(limit) {
                0 => None,
                more => Some(format!("{more} more")),
            };
            body.push_str(&format!(
                "- Waiting for the minimum release age: {}\n",
                shown.chain(more).join(", ")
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
            && status.waiting.is_empty()
            && status.closed.is_empty()
        {
            body.push_str("Up to date.\n");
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
            groups,
            open,
            found,
            "https://github.com/o/r/actions/runs",
        )
    }

    fn section<'a>(body: &'a str, name: &str) -> &'a str {
        let (_, rest) = body.split_once(&format!("### {name}\n\n")).unwrap();
        rest.split("\n\n").next().unwrap().trim_end()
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
        assert!(body1.starts_with(MARKER));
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
