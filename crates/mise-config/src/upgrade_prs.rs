//! `[upgrade_prs]`: groups that split `mise upgrade --pr` into one pull request each.

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::de::value::{SeqAccessDeserializer, StrDeserializer};
use serde::{Deserialize, Deserializer, Serialize};

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// What a group name may be: letters and digits, with a single `.`, `_` or `-`
/// between them. It becomes part of a git branch name, and no group's branch
/// has the `--` that starts a breaking update's branch after the group name.
pub const GROUP_NAME_PATTERN: &str = "^[A-Za-z0-9]+([._-][A-Za-z0-9]+)*$";

/// The branch prefix a group's branch gets when `branch_prefix` is not set.
pub const DEFAULT_BRANCH_PREFIX: &str = "mise/upgrade-";

/// The first line of a group's commit message when `commit_message` is not set.
pub const DEFAULT_COMMIT_MESSAGE: &str = "chore(deps): {{ summary }}";

/// groups that split `mise upgrade --pr` into one pull request each; a tool or package goes to the first group, in the order they are written, that matches it
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpgradePrsConfig {
    /// a shared file to take `[upgrade_prs]` from, which this table adds to and overrides: a `git::` URL of a TOML file that holds only `[upgrade_prs]`, such as "git::https://github.com/org/shared.git//upgrade-prs.toml", with `?ref=` for a branch, a tag or a commit other than the default branch. A group here comes before the shared ones, or changes the keys it sets in the shared group of its name
    pub extends: Option<String>,
    /// only upgrade to releases older than this duration (7d) or published before this date, in every group that does not set its own
    pub minimum_release_age: Option<String>,
    /// the days, in UTC, on which `mise upgrade --pr` runs the regular updates of every group that does not set its own schedule: "daily", a day such as "monday", or a list of days. On the other days a group takes only security fixes. An empty list leaves only those. A group that --group names runs on any day
    #[schemars(extend("default" = "daily"))]
    pub schedule: Option<Schedule>,
    /// on the days a group's schedule leaves out, open a pull request with only the updates that fix a known vulnerability; set to false to do nothing on those days
    #[schemars(extend("default" = true))]
    pub security: Option<bool>,
    /// what each group's branch name starts with; the group's name follows it
    #[schemars(extend("default" = DEFAULT_BRANCH_PREFIX))]
    pub branch_prefix: Option<String>,
    /// the first line of each group's commit message, which is also its pull request's title: a Tera template with `summary` (what mise changed, starting in lowercase, such as "update node to 26.15.0"), `group` (the group's name) and `breaking` (true in a breaking update's own pull request)
    #[schemars(extend("default" = DEFAULT_COMMIT_MESSAGE))]
    pub commit_message: Option<String>,
    /// author emails, such as a CI bot's, whose commits on top of mise's commit are fixups: mise keeps them while it has nothing new for the pull request and replaces them with its next update, instead of leaving the branch alone as it does for other commits. Matched without regard to case. A commit whose message ends with a `Mise-Upgrade-Fixup: <branch>` trailer is a fixup whoever made it
    #[serde(default)]
    pub fixup_authors: Vec<String>,
    /// turn on auto-merge for the pull request of every group that does not set its own automerge
    #[serde(default)]
    pub automerge: bool,
    /// also turn on auto-merge for pull requests with an update its provider calls breaking, in every group that has automerge and does not set its own automerge_breaking; without it those wait for review
    #[serde(default)]
    pub automerge_breaking: bool,
    /// comment the release notes of the new versions on each pull request, copied from the GitHub releases of the tools and packages it updates; set to false to leave them out
    #[schemars(extend("default" = true))]
    pub release_notes: Option<bool>,
    /// keep one issue in the repository that lists, for each group, its open pull requests, the releases waiting for minimum_release_age, the pull requests someone closed that are not opened again, and whether its last run failed; needs a token with write access to Issues
    #[serde(default)]
    pub dashboard: bool,
    /// the groups, each opening its own pull request on the branch named after it
    #[serde(default)]
    #[schemars(extend("propertyNames" = {"pattern": GROUP_NAME_PATTERN}))]
    pub groups: IndexMap<String, UpgradePrGroup>,
    // The table as the file spells it, which tells a key that was left out from
    // one set to its default. Kept only with `extends`, for `extending`.
    #[serde(skip)]
    pub written: toml::Table,
}

impl UpgradePrsConfig {
    /// What each group's branch name starts with.
    pub fn branch_prefix(&self) -> &str {
        self.branch_prefix
            .as_deref()
            .unwrap_or(DEFAULT_BRANCH_PREFIX)
    }

    /// The template of `group`'s commit message's first line.
    pub fn commit_message<'a>(&'a self, group: &'a UpgradePrGroup) -> &'a str {
        group
            .commit_message
            .as_deref()
            .or(self.commit_message.as_deref())
            .unwrap_or(DEFAULT_COMMIT_MESSAGE)
    }

    /// This table on top of the one `shared` declares, which `extends` named.
    ///
    /// A key set here replaces the shared one, a list whole. A group only one of
    /// the two has is taken as it is: this table's come first, so that they
    /// match before the shared ones, which usually end in a catch-all. A group
    /// both have stays in its shared place, and its keys are replaced one by one.
    ///
    /// Group keys beat top-level ones, except that turning `automerge` or
    /// `automerge_breaking` off at the top here also turns it off in the shared
    /// groups: a project that says nothing may merge by itself has to be right.
    pub fn extending(&self, shared: &SharedUpgradePrs) -> Result<Self, toml::de::Error> {
        let mut own = self.written.clone();
        own.remove("extends");
        let mut own_groups = take_groups(&mut own);
        let mut merged = shared.table.clone();
        let shared_groups = take_groups(&mut merged);
        let vetoed = ["automerge", "automerge_breaking"]
            .into_iter()
            .filter(|key| own.get(*key).and_then(toml::Value::as_bool) == Some(false))
            .collect::<Vec<_>>();
        merged.extend(own);
        let mut changes = toml::Table::new();
        let mut groups = toml::Table::new();
        for (name, group) in std::mem::take(&mut own_groups) {
            let into = match shared_groups.contains_key(&name) {
                true => &mut changes,
                false => &mut groups,
            };
            into.insert(name, group);
        }
        for (name, mut group) in shared_groups {
            if let Some(group) = group.as_table_mut() {
                for key in &vetoed {
                    group.remove(*key);
                }
                if let Some(toml::Value::Table(change)) = changes.remove(&name) {
                    group.extend(change);
                }
            }
            groups.insert(name, group);
        }
        merged.insert("groups".into(), toml::Value::Table(groups));
        merged.try_into()
    }

    /// Whether the file with this table sets `key` in `group` itself.
    pub fn writes(&self, group: &str, key: &str) -> bool {
        self.written
            .get("groups")
            .and_then(|groups| groups.get(group)?.get(key))
            .is_some()
    }

    /// The days `group`'s regular updates run.
    pub fn schedule<'a>(&'a self, group: &'a UpgradePrGroup) -> &'a Schedule {
        const DAILY: &Schedule = &Schedule::One(ScheduleDay::Daily);
        group
            .schedule
            .as_ref()
            .or(self.schedule.as_ref())
            .unwrap_or(DAILY)
    }

    /// Whether `group` takes security fixes on the days its schedule leaves out.
    pub fn security(&self, group: &UpgradePrGroup) -> bool {
        group.security.or(self.security).unwrap_or(true)
    }

    /// Whether the table says on which days groups run.
    pub fn is_scheduled(&self) -> bool {
        self.schedule.is_some() || self.groups.values().any(|group| group.schedule.is_some())
    }

    /// Whether pull requests get a comment with release notes.
    pub fn release_notes(&self) -> bool {
        self.release_notes.unwrap_or(true)
    }

    /// Whether `group`'s pull request merges once its required checks pass.
    pub fn automerge(&self, group: &UpgradePrGroup) -> bool {
        group.automerge.unwrap_or(self.automerge)
    }

    /// Whether the pull requests of the breaking updates split off `group`
    /// merge once their required checks pass.
    pub fn automerge_breaking(&self, group: &UpgradePrGroup) -> bool {
        self.automerge(group) && group.automerge_breaking.unwrap_or(self.automerge_breaking)
    }
}

/// one pull request: the tools and the dependency provider packages it takes, and how it upgrades them; any other key names a dependency provider (cargo, npm, bundler, go, poetry, uv, composer, nuget, maven, gradle, github-actions, docker, kubernetes, helm, git-submodule, nix, terraform, pip, or a [deps.<name>.upgrade] provider) and lists globs of the package names it takes
// No deny_unknown_fields: the provider keys are the flattened map.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
pub struct UpgradePrGroup {
    /// false leaves the group out, such as one a shared file declares; what it would take goes to a later group
    pub enabled: Option<bool>,
    /// globs of the tools this group upgrades, as named in [tools]; a tool goes to the first group with bump or pin that matches it and to the first without, and the one with bump then only changes its requirement
    #[serde(default)]
    pub tools: Vec<String>,
    /// globs of tools this group leaves to a later group
    #[serde(default)]
    pub exclude_tools: Vec<String>,
    /// also take the tools that tasks declare in their own `tools`, by the same `tools` and `exclude_tools`, as `mise upgrade --include-task-tools` does. A task's tool is upgraded by itself, and with bump or pin its new version is written where the task declares it, except that a version from a template expression or a remote task file stays as it is, with a warning
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_task_tools: bool,
    /// require one explicitly named Cargo crate and one tool to resolve to the same version before opening a pull request
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub same_version: bool,
    /// the days, in UTC, on which `mise upgrade --pr` runs this group's regular updates: "daily", a day such as "monday", or a list of days; overrides upgrade_prs.schedule
    pub schedule: Option<Schedule>,
    /// whether the group takes security fixes on the days its schedule leaves out; overrides upgrade_prs.security
    pub security: Option<bool>,
    /// upgrade past the configured ranges and write the new versions, as `mise upgrade --bump` and `mise deps upgrade --bump` do
    #[serde(default)]
    pub bump: bool,
    /// an expr-lang condition that bump and pin wait for, such as `semver(rust_version, ">1.97")`: while it is false, the group updates only within the configured ranges. It sees `rust_version`, the rust-version of the Cargo.toml in the group's directory, and `semver(version, range)` compares a version with a range as Cargo writes one
    #[schemars(example = "semver(rust_version, \">1.97\")")]
    pub bump_when: Option<String>,
    /// write the exact version each tool resolves to, as `mise upgrade --bump --pin` does; implies bump for tools
    #[serde(default)]
    pub pin: bool,
    /// "separate" opens a pull request of its own, on the <group branch>--<provider>/<package> branch, for each package update its provider calls breaking; "grouped" opens one for all of them, on the <group branch>--breaking branch; tools are never split
    #[serde(default)]
    pub breaking: Breaking,
    /// the directory, relative to the project of the config that declares [upgrade_prs], whose config and dependencies this group upgrades; its tools are those that config declares
    pub dir: Option<String>,
    /// only upgrade to releases older than this duration (7d) or published before this date; overrides upgrade_prs.minimum_release_age
    pub minimum_release_age: Option<String>,
    /// packages exempt from minimum_release_age: crates, npm, Composer, NuGet, Maven and Gradle packages, Go modules, GitHub Actions repositories, Docker images, Helm charts, git submodules, or Terraform providers and modules
    #[serde(default)]
    pub age_exclude: Vec<String>,
    /// project-relative files or directories the nuget, maven, gradle, docker, kubernetes, helm, terraform and pip providers skip
    #[serde(default)]
    pub exclude_paths: Vec<String>,
    /// packages this group leaves as they are: globs of cargo, npm, go, bundler, composer, nuget, maven, gradle, poetry, uv, pip and `plan` provider packages, or the exact name of an action, reusable workflow, image, image:tag, chart, submodule, flake input, or Terraform provider or module; they do not go to a later group, and an excluded action is left alone by every group in the same directory. An update that would still move one, because another package needs a newer release of it, fails. Custom `run` providers update everything, so a group that takes one cannot set it
    #[serde(default)]
    pub exclude_packages: Vec<String>,
    /// the versions this group may take of cargo or npm packages, by a glob of package names: a range as Cargo or npm writes one, such as typescript = "<7". Newer releases within the range still arrive. Only for groups that take no other provider
    #[serde(default)]
    pub allowed_versions: IndexMap<String, String>,
    /// globs of the source repository URLs this group's packages come from, such as "https://github.com/jdx/*"; a package must match one as well as its provider's globs. Only cargo packages have one, read from each crate's `repository` with `cargo metadata`
    #[serde(default)]
    pub source_urls: Vec<String>,
    /// a task to run after upgrading; the group opens no pull request if it fails
    pub verify: Option<String>,
    /// the first line of this group's commit message and its pull request's title; overrides upgrade_prs.commit_message
    pub commit_message: Option<String>,
    /// turn on auto-merge for the group's pull request, so it merges once its required checks pass, by squash if the repository allows it, else a merge commit, else rebase, or on GitLab as the project is set up; a pull request with an update its provider calls breaking waits for review unless automerge_breaking is set; overrides upgrade_prs.automerge
    pub automerge: Option<bool>,
    /// also turn on auto-merge for pull requests with an update its provider calls breaking, when the group has automerge; overrides upgrade_prs.automerge_breaking
    pub automerge_breaking: Option<bool>,
    /// globs of package names, keyed by dependency provider
    #[serde(flatten)]
    pub providers: IndexMap<String, Vec<String>>,
}

// Deserialized by hand: `#[serde(untagged)]` reports only that no variant matched, not which
// days there are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum Schedule {
    One(ScheduleDay),
    /// each day in the list; none when it is empty
    Many(Vec<ScheduleDay>),
}

impl Schedule {
    fn days(&self) -> &[ScheduleDay] {
        match self {
            Self::One(day) => std::slice::from_ref(day),
            Self::Many(days) => days,
        }
    }

    /// Whether `today`, a day of the week, is in it.
    pub fn includes(&self, today: ScheduleDay) -> bool {
        self.days()
            .iter()
            .any(|day| *day == ScheduleDay::Daily || *day == today)
    }
}

impl std::fmt::Display for Schedule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, day) in self.days().iter().enumerate() {
            let comma = if i > 0 { ", " } else { "" };
            write!(f, "{comma}{}", day.name())?;
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for Schedule {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Schedule;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("\"daily\", a day such as \"monday\", or a list of days")
            }

            fn visit_str<E: serde::de::Error>(self, day: &str) -> Result<Schedule, E> {
                ScheduleDay::deserialize(StrDeserializer::new(day)).map(Schedule::One)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                days: A,
            ) -> Result<Schedule, A::Error> {
                Vec::deserialize(SeqAccessDeserializer::new(days)).map(Schedule::Many)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// a day of the week in UTC, or "daily" for all of them
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleDay {
    Daily,
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl ScheduleDay {
    /// The days of a week, which starts on Monday.
    pub const WEEK: [Self; 7] = [
        Self::Monday,
        Self::Tuesday,
        Self::Wednesday,
        Self::Thursday,
        Self::Friday,
        Self::Saturday,
        Self::Sunday,
    ];

    /// The day as a config spells it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Monday => "monday",
            Self::Tuesday => "tuesday",
            Self::Wednesday => "wednesday",
            Self::Thursday => "thursday",
            Self::Friday => "friday",
            Self::Saturday => "saturday",
            Self::Sunday => "sunday",
        }
    }
}

/// whether a group's breaking package updates stay in its pull request, get one each, or share another one
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Breaking {
    /// breaking updates stay in the group's pull request
    #[default]
    Together,
    /// each breaking update gets a pull request of its own
    Separate,
    /// the group's breaking updates share one pull request, apart from its other updates
    Grouped,
}

/// `[upgrade_prs]` as a mise.toml has it. Every command loads the file, and only
/// the ones that work on update pull requests need this table, so one written for
/// a newer mise stops those and nothing else.
#[derive(Debug, Clone)]
pub struct UpgradePrsTable(Result<toml::Value, String>);

impl<'de> Deserialize<'de> for UpgradePrsTable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Some TOML does not fit a `toml::Value`, such as an integer over 64
        // bits. The file is parsed already, so the keys after it are still read.
        let value = toml::Value::deserialize(deserializer);
        Ok(Self(value.map_err(|err| err.to_string())))
    }
}

impl UpgradePrsTable {
    /// The table, or what this mise cannot read in it.
    pub fn read(&self) -> Result<UpgradePrsConfig, toml::de::Error> {
        let value = self.0.as_ref().map_err(serde::de::Error::custom)?;
        let mut config: UpgradePrsConfig = value.clone().try_into()?;
        if config.extends.is_some()
            && let toml::Value::Table(table) = value
        {
            config.written = table.clone();
        }
        Ok(config)
    }
}

fn take_groups(table: &mut toml::Table) -> toml::Table {
    match table.remove("groups") {
        Some(toml::Value::Table(groups)) => groups,
        _ => Default::default(),
    }
}

/// The `[upgrade_prs]` table of a file that `extends` names.
#[derive(Debug, Clone)]
pub struct SharedUpgradePrs {
    table: toml::Table,
    config: UpgradePrsConfig,
}

impl SharedUpgradePrs {
    /// Reads a shared file, which holds an `[upgrade_prs]` table and nothing
    /// else, so that it brings no tools, env, hooks, tasks or settings.
    pub fn parse(body: &str) -> jdx_err::Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            upgrade_prs: UpgradePrsConfig,
        }
        let config = toml::from_str::<File>(body)?.upgrade_prs;
        if config.extends.is_some() {
            jdx_err::bail!("a shared file cannot use extends itself");
        }
        for (name, group) in &config.groups {
            // It goes on the command line of `mise run`.
            if let Some(task) = &group.verify
                && (task.is_empty() || task.starts_with('-'))
            {
                jdx_err::bail!(
                    "[upgrade_prs.groups.{name}] verify: {task:?} is not the name of a task"
                );
            }
        }
        let mut file = toml::from_str::<toml::Table>(body)?;
        let Some(toml::Value::Table(table)) = file.remove("upgrade_prs") else {
            jdx_err::bail!("upgrade_prs is not a table");
        };
        Ok(Self { table, config })
    }

    pub fn has_group(&self, name: &str) -> bool {
        self.config.groups.contains_key(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_keys_are_globs() {
        let config: UpgradePrsConfig = toml::from_str(
            r#"
            minimum_release_age = "7d"
            [groups.aube]
            cargo = ["aube", "aube-*"]
            tools = ["aube"]
            bump = true
            [groups.cargo]
            cargo = ["*"]
            breaking = "separate"
            "#,
        )
        .unwrap();
        assert_eq!(config.branch_prefix(), "mise/upgrade-");
        let names: Vec<_> = config.groups.keys().collect();
        assert_eq!(names, ["aube", "cargo"]);
        let aube = &config.groups["aube"];
        assert_eq!(aube.providers["cargo"], ["aube", "aube-*"]);
        assert_eq!(aube.tools, ["aube"]);
        assert!(aube.bump);
        assert!(!aube.providers.contains_key("bump"));
        assert_eq!(config.groups["cargo"].breaking, Breaking::Separate);
    }

    #[test]
    fn a_table_for_a_newer_mise_fails_only_when_read() {
        #[derive(Deserialize)]
        struct File {
            upgrade_prs: UpgradePrsTable,
        }
        let read = |body: &str| toml::from_str::<File>(body).unwrap().upgrade_prs.read();
        for (body, error) in [
            ("[upgrade_prs]\nnot_a_key = 1", "unknown field `not_a_key`"),
            (
                "[upgrade_prs.groups.a]\nbreaking = \"later\"",
                "unknown variant `later`",
            ),
            ("upgrade_prs = 1", "invalid type"),
            ("[upgrade_prs]\na = 99999999999999999999", "integer"),
            (
                "[upgrade_prs]\na = { \"$__toml_private_datetime\" = \"none\" }",
                "",
            ),
        ] {
            let err = read(body).unwrap_err().to_string();
            assert!(err.contains(error), "{err}");
        }
        let config = read("[upgrade_prs]\n[upgrade_prs.groups.b]\n[upgrade_prs.groups.a]").unwrap();
        assert_eq!(config.groups.keys().collect::<Vec<_>>(), ["b", "a"]);
        assert!(config.written.is_empty());
        let config = read("[upgrade_prs]\nextends = \"x\"\nautomerge = false").unwrap();
        assert!(config.written.contains_key("automerge"));
    }

    #[test]
    fn a_group_overrides_the_schedule() {
        let config: UpgradePrsConfig = toml::from_str(
            r#"
            schedule = "tuesday"
            security = false
            [groups.weekly]
            cargo = ["a"]
            [groups.daily]
            cargo = ["b"]
            schedule = "daily"
            security = true
            [groups.twice]
            cargo = ["c"]
            schedule = ["monday", "thursday"]
            [groups.never]
            cargo = ["d"]
            schedule = []
            "#,
        )
        .unwrap();
        let days = |name: &str| -> Vec<&str> {
            let schedule = config.schedule(&config.groups[name]);
            let week = ScheduleDay::WEEK.into_iter();
            week.filter(|day| schedule.includes(*day))
                .map(ScheduleDay::name)
                .collect()
        };
        assert_eq!(days("weekly"), ["tuesday"]);
        assert_eq!(days("daily").len(), 7);
        assert_eq!(days("twice"), ["monday", "thursday"]);
        assert!(days("never").is_empty());
        assert!(!config.security(&config.groups["weekly"]));
        assert!(config.security(&config.groups["daily"]));
        assert!(config.is_scheduled());
        let schedule = config.schedule(&config.groups["twice"]);
        assert_eq!(schedule.to_string(), "monday, thursday");
    }

    #[test]
    fn without_a_schedule_every_day_is_due() {
        let config: UpgradePrsConfig = toml::from_str("[groups.a]\ncargo = [\"a\"]").unwrap();
        let schedule = config.schedule(&config.groups["a"]);
        assert!(ScheduleDay::WEEK.iter().all(|day| schedule.includes(*day)));
        assert!(config.security(&config.groups["a"]));
        assert!(!config.is_scheduled());
    }

    #[test]
    fn a_wrong_day_names_the_right_ones() {
        for toml in ["schedule = \"weekly\"", "schedule = [\"weekly\"]"] {
            let err = toml::from_str::<UpgradePrsConfig>(toml).unwrap_err();
            let err = err.to_string();
            assert!(
                err.contains("`weekly`") && err.contains("`monday`"),
                "{err}"
            );
        }
        let err = toml::from_str::<UpgradePrsConfig>("schedule = 1").unwrap_err();
        assert!(err.to_string().contains("a list of days"), "{err}");
    }

    #[test]
    fn a_group_overrides_automerge() {
        let config = |toml: &str| -> Vec<bool> {
            let config: UpgradePrsConfig = toml::from_str(toml).unwrap();
            config
                .groups
                .values()
                .map(|group| config.automerge(group))
                .collect()
        };
        let groups = r#"
            [groups.unset]
            cargo = ["a"]
            [groups.on]
            cargo = ["b"]
            automerge = true
            [groups.off]
            cargo = ["c"]
            automerge = false
            "#;
        assert_eq!(config(groups), [false, true, false]);
        assert_eq!(
            config(&format!("automerge = true\n{groups}")),
            [true, true, false]
        );
    }

    #[test]
    fn automerge_breaking_needs_automerge() {
        let config = |toml: &str| -> Vec<bool> {
            let config: UpgradePrsConfig = toml::from_str(toml).unwrap();
            config
                .groups
                .values()
                .map(|group| config.automerge_breaking(group))
                .collect()
        };
        let groups = r#"
            [groups.unset]
            cargo = ["a"]
            [groups.on]
            cargo = ["b"]
            automerge_breaking = true
            [groups.off]
            cargo = ["c"]
            automerge_breaking = false
            [groups.held]
            cargo = ["d"]
            automerge = false
            automerge_breaking = true
            "#;
        assert_eq!(config(groups), [false; 4]);
        assert_eq!(
            config(&format!("automerge = true\n{groups}")),
            [false, true, false, false]
        );
        assert_eq!(
            config(&format!(
                "automerge = true\nautomerge_breaking = true\n{groups}"
            )),
            [true, true, false, false]
        );
        assert_eq!(
            config(&format!("automerge_breaking = true\n{groups}")),
            [false; 4]
        );
    }

    fn parse(body: &str) -> UpgradePrsConfig {
        let table: toml::Table = toml::from_str(body).unwrap();
        UpgradePrsConfig {
            written: table.clone(),
            ..table.try_into().unwrap()
        }
    }

    const SHARED: &str = r#"
        [upgrade_prs]
        minimum_release_age = "7d"
        automerge = true
        [upgrade_prs.groups.tools]
        tools = ["*"]
        bump = true
        [upgrade_prs.groups.cargo]
        cargo = ["*"]
        bump = true
        breaking = "separate"
        automerge = true
        [upgrade_prs.groups.docker]
        docker = ["*"]
        exclude_packages = ["a", "b"]
        automerge = false
        "#;

    fn extend(own: &str) -> UpgradePrsConfig {
        let shared = SharedUpgradePrs::parse(SHARED).unwrap();
        parse(own).extending(&shared).unwrap()
    }

    #[test]
    fn own_groups_come_first_and_changed_ones_keep_their_place() {
        let merged = extend(
            r#"
            extends = "x"
            branch_prefix = "deps/"
            [groups.docker]
            exclude_packages = ["c"]
            [groups.wasm]
            cargo = ["wasm-bindgen"]
            [groups.tools]
            bump = false
            exclude_tools = ["node"]
            [groups.node]
            tools = ["node"]
            "#,
        );
        assert_eq!(merged.extends, None);
        assert_eq!(merged.branch_prefix(), "deps/");
        assert_eq!(merged.minimum_release_age.as_deref(), Some("7d"));
        assert!(merged.automerge);
        let names: Vec<_> = merged.groups.keys().collect();
        assert_eq!(names, ["wasm", "node", "tools", "cargo", "docker"]);
        // false is a change too, and the keys left out stay
        let tools = &merged.groups["tools"];
        assert!(!tools.bump);
        assert_eq!(tools.tools, ["*"]);
        assert_eq!(tools.exclude_tools, ["node"]);
        // a list is replaced whole
        let docker = &merged.groups["docker"];
        assert_eq!(docker.exclude_packages, ["c"]);
        assert_eq!(docker.providers["docker"], ["*"]);
        assert_eq!(merged.groups["cargo"].breaking, Breaking::Separate);
    }

    #[test]
    fn without_groups_of_its_own_a_table_takes_the_shared_ones() {
        let merged = extend("extends = \"x\"");
        let names: Vec<_> = merged.groups.keys().collect();
        assert_eq!(names, ["tools", "cargo", "docker"]);
    }

    #[test]
    fn turning_automerge_off_reaches_the_shared_groups() {
        let on = |own: &str| -> Vec<bool> {
            let merged = extend(own);
            let groups = merged.groups.values();
            groups.map(|group| merged.automerge(group)).collect()
        };
        assert_eq!(on("extends = \"x\""), [true, true, false]);
        assert_eq!(on("extends = \"x\"\nautomerge = false"), [false; 3]);
        // except in a group that this file turns it on for
        assert_eq!(
            on("extends = \"x\"\nautomerge = false\ngroups.cargo.automerge = true"),
            [false, true, false]
        );
        // and turning it on does not reach a shared group that waits for review
        assert_eq!(on("extends = \"x\"\nautomerge = true"), [true, true, false]);
    }

    #[test]
    fn a_shared_file_holds_only_upgrade_prs() {
        let error = |body: &str| {
            let err = SharedUpgradePrs::parse(body).unwrap_err();
            format!("{err:#}")
        };
        for key in ["tools", "env", "hooks", "tasks", "settings", "include"] {
            let body = format!("{key} = {{}}\n[upgrade_prs]\n");
            assert!(error(&body).contains(&format!("unknown field `{key}`")));
        }
        assert!(error("").contains("upgrade_prs"));
        assert!(error("[upgrade_prs]\nunknown = 1").contains("unknown field"));
        assert!(error("[upgrade_prs]\nextends = \"x\"").contains("cannot use extends"));
        for task in ["--tool=node@1", ""] {
            let body = format!("[upgrade_prs.groups.a]\nverify = {task:?}");
            assert!(error(&body).contains("is not the name of a task"));
        }
    }

    #[test]
    fn allowed_versions_are_ranges_by_package() {
        let group: UpgradePrGroup = toml::from_str(
            r#"
            npm = ["*"]
            allowed_versions = { typescript = "<7", "@types/*" = "<25" }
            "#,
        )
        .unwrap();
        assert_eq!(group.allowed_versions["typescript"], "<7");
        assert_eq!(group.allowed_versions["@types/*"], "<25");
        assert!(!group.providers.contains_key("allowed_versions"));
    }

    #[test]
    fn a_provider_key_takes_a_list() {
        assert!(toml::from_str::<UpgradePrGroup>("cargo = \"*\"").is_err());
        assert!(toml::from_str::<UpgradePrGroup>("breaking = \"apart\"").is_err());
    }
}
