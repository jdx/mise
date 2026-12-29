//! Raises the requirements in a Gemfile.
//!
//! A Gemfile is Ruby, so mise only edits a `gem` line that gives its name and
//! requirement as plain strings, and only once Bundler has read the same ones
//! from it. Bundler finds the newer releases itself, from a Gemfile that reads
//! the project's and lets those gems go past their requirement. It uses the
//! project's sources and credentials for that as it does for the project.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};
use regex::Regex;

use super::clauses::{self, Clause, Target};
use super::{DepsCommand, ProjectLock, bump, inputs};
use crate::cli::upgrade_pr::lock_changes::all_packages;

/// The Gemfile Bundler resolves instead of the project's.
const WRAPPER: &str = include_str!("gemfile.rb");

/// A `gem` line whose name and requirement are plain strings.
#[derive(Debug)]
struct Gem {
    /// Counted from one, as Ruby does.
    line: usize,
    name: String,
    /// Each requirement as it is written.
    versions: Vec<String>,
    clauses: Vec<Clause>,
}

/// The gems in `text` that mise can edit. One that Ruby never gets to, as in a
/// string of several lines, can be among them: Bundler says which it read.
fn gems(text: &str) -> Vec<Gem> {
    read_gems(text).0
}

/// The same, and the line and name of each other gem that has a requirement.
fn read_gems(text: &str) -> (Vec<Gem>, Vec<(usize, String)>) {
    const STRING: &str = r#"(?:'[^'\\\t,]*'|"[^"\\#\t,]*")"#;
    static GEM: LazyLock<Regex> = LazyLock::new(|| {
        // What follows has to be another argument or the end of the call.
        let line = format!(
            r#"^\s*gem(?:\s+|\s*\(\s*)({STRING})((?:\s*,\s*{STRING})*)\s*(?:\)|,|#|$|\b(?:if|unless)\b)"#
        );
        Regex::new(&line).unwrap()
    });
    static OPTION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^(?:\w+:(?:[^:]|$)|:\w+\s*=>|['"]\w+['"]\s*=>)"#).unwrap());
    static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(STRING).unwrap());
    // One with a letter in it is a prerelease.
    static CLAUSE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(~>|!=|<=|>=|=|<|>|)\s*([0-9][0-9.]*)\s*$").unwrap());
    let mut gems = vec![];
    let mut others = vec![];
    for (at, content) in inputs::ruby_lines(text) {
        let Some(captures) = GEM.captures(content) else {
            continue;
        };
        let line = text[..at].matches('\n').count() + 1;
        let name = captures[1][1..captures[1].len() - 1].to_string();
        let requirements = captures.get(2).expect("the group can be empty");
        // `gem "rack", VERSION` has a requirement too, only not a plain one.
        let rest = content[requirements.end()..].trim_start();
        let next = rest.strip_prefix(',').map(str::trim_start);
        if requirements.is_empty() && next.is_some_and(|next| !OPTION.is_match(next)) {
            others.push((line, name));
            continue;
        }
        let mut versions = vec![];
        let mut clauses = vec![];
        for literal in VERSION.find_iter(requirements.as_str()) {
            let version = &literal.as_str()[1..literal.len() - 1];
            let offset = at + requirements.start() + literal.start() + 1;
            let Some(clause) = CLAUSE.captures(version) else {
                break;
            };
            let number = clause.get(2).expect("a group that always matches");
            clauses.push(Clause {
                op: clause[1].to_string(),
                version: number.as_str().to_string(),
                span: offset + number.start()..offset + number.end(),
            });
            versions.push(version.to_string());
        }
        let all_read = versions.len() == VERSION.find_iter(requirements.as_str()).count();
        if !all_read || !clauses::is_supported(&clauses) {
            others.push((line, name));
            continue;
        }
        gems.push(Gem {
            line,
            name,
            versions,
            clauses,
        });
    }
    (gems, others)
}

fn report_computed(name: &str, line: usize) {
    info!(
        "leaving {name} as it is: mise cannot edit its requirement on line {line} of the Gemfile"
    );
}

/// The version of a gem in Gemfile.lock without the platform it is built for.
fn without_platform(version: &str) -> &str {
    version.split('-').next().unwrap_or(version)
}

/// The oldest of the releases of `name` in `packages`, if they are all stable.
fn locked(packages: &BTreeSet<(String, String)>, name: &str) -> Option<Target> {
    let versions = packages.iter().filter(|(package, _)| package == name);
    let versions: Option<Vec<Target>> = versions
        .map(|(_, version)| Target::new(without_platform(version)))
        .collect();
    let versions = versions?;
    let oldest = versions.iter().find(|version| {
        let least = [(">=", version.text.as_str())];
        versions
            .iter()
            .all(|other| clauses::gem_accepts(&least, other))
    });
    oldest.cloned()
}

impl ProjectLock {
    /// The gems a bump could raise the requirement of.
    pub(super) fn gem_requirement_names(&self) -> Result<BTreeSet<String>> {
        let gems = gems(&std::fs::read_to_string(&self.manifest)?).into_iter();
        Ok(gems.map(|gem| gem.name).collect())
    }

    /// Plans raising the requirements of `selected`, or of every gem.
    pub(super) async fn plan_gems(
        &self,
        selected: &[String],
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<bump::Plan> {
        let root = dunce::canonicalize(self.manifest.parent().expect("absolute manifest path"))?;
        let path = root.join("Gemfile");
        let text = std::fs::read_to_string(&path)?;
        let (gems, others) = read_gems(&text);
        for name in selected {
            if !gems.iter().any(|gem| gem.name == *name) {
                bail!(
                    "no supported requirement for {name}: mise raises only one that the Gemfile gives as plain strings"
                );
            }
        }
        let wanted = |gem: &&Gem| {
            (selected.is_empty() || selected.contains(&gem.name))
                && !self.limits.excludes(&gem.name)
                && clauses::has_ceiling(&gem.clauses)
        };
        let at = |gem: &Gem| (gem.line, gem.name.clone());
        let editable: BTreeSet<_> = gems.iter().map(at).collect();
        let before = std::fs::read_to_string(&self.lockfile)?;
        let packages = all_packages(&self.lockfile, &before)?;
        let locks: BTreeSet<&str> = packages.iter().map(|(name, _)| name.as_str()).collect();
        // Bundler updates only a gem it has, which one in a branch that Ruby does
        // not take need not be.
        let (gems, missing): (Vec<_>, Vec<_>) = gems
            .iter()
            .filter(wanted)
            .partition(|gem| locks.contains(gem.name.as_str()));
        for gem in missing {
            info!(
                "leaving {} as it is: Gemfile.lock does not have it",
                gem.name
            );
        }
        let mut plan = bump::Plan::default();
        if gems.is_empty() {
            // Bundler has nothing to look for, so it does not say what it read.
            for (line, name) in others {
                if selected.is_empty() && !self.limits.excludes(&name) {
                    report_computed(&name, line);
                }
            }
            return Ok(plan);
        }
        let asked: BTreeSet<_> = gems.iter().copied().map(at).collect();
        let (after, calls) = self
            .resolve_gems(&path, &gems, &before, env, remove)
            .await?;
        let texts = (before.clone(), after.clone());
        if selected.is_empty() {
            for call in &calls {
                if self.limits.excludes(&call.name) {
                    continue;
                }
                match call.what.as_str() {
                    "relaxed" => {}
                    // Not one that mise had Bundler raise.
                    "computed" if editable.difference(&asked).contains(&call.at()) => {}
                    "computed" => report_computed(&call.name, call.line),
                    file => info!(
                        "leaving {} as it is: mise edits only the Gemfile, and {file} requires it",
                        call.name
                    ),
                }
            }
        }
        let before = packages;
        let after = all_packages(&self.lockfile, &after)?;
        let mut edits = vec![];
        for gem in gems {
            let read = |call: &Call| {
                call.what == "relaxed" && call.line == gem.line && call.name == gem.name
            };
            let Some(target) = locked(&after, &gem.name).filter(|_| calls.iter().any(read)) else {
                continue;
            };
            let accepts = |versions: &[&str]| {
                let ops = gem.clauses.iter().map(|clause| clause.op.as_str());
                clauses::gem_accepts(&ops.zip(versions.iter().copied()).collect_vec(), &target)
            };
            let written = gem.clauses.iter().map(|clause| clause.version.as_str());
            if accepts(&written.collect_vec()) {
                continue;
            }
            let raised = clauses::raise(&gem.clauses, &target).unwrap_or_default();
            let from = gem.versions.iter().join(", ");
            if raised.len() != gem.clauses.len()
                || !accepts(&raised.iter().map(String::as_str).collect_vec())
            {
                info!(
                    "leaving {} {from} as it is: mise cannot raise it to {}",
                    gem.name, target.text
                );
                continue;
            }
            let to = gem.versions.iter().zip(&gem.clauses).zip(&raised);
            let to = to.map(|((text, clause), raised)| {
                let at = text.len() - text.trim_end().len() + clause.version.len();
                let (op, rest) = text.split_at(text.len() - at);
                format!("{op}{raised}{}", &rest[clause.version.len()..])
            });
            plan.changes.push(bump::Change {
                path: "Gemfile".into(),
                name: gem.name.clone(),
                from,
                to: to.collect_vec().join(", "),
                to_name: None,
                breaking: locked(&before, &gem.name)
                    .is_none_or(|old| clauses::is_breaking(&old.text, &target)),
            });
            let spans = gem.clauses.iter().map(|clause| clause.span.clone());
            edits.extend(spans.zip(raised));
        }
        if !plan.changes.is_empty() {
            self.limits.check(&self.lockfile, &texts.0, &texts.1)?;
            plan.raised = self.raised(&plan, &texts.0, &texts.1)?;
        }
        plan.edit(&path, &text, edits);
        Ok(plan)
    }

    /// The lockfile Bundler makes when `gems` can take any newer release, and
    /// what it read of the Gemfile on the way.
    async fn resolve_gems(
        &self,
        gemfile: &std::path::Path,
        gems: &[&Gem],
        lockfile: &str,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<(String, Vec<Call>)> {
        let root = gemfile.parent().expect("a file in a directory");
        let temp = super::private_tempdir()?;
        let dir = dunce::canonicalize(temp.path())?;
        std::fs::write(dir.join("Gemfile"), WRAPPER)?;
        let lock = dir.join("Gemfile.lock");
        std::fs::write(&lock, lockfile)?;
        let requirements = gems.iter().map(|gem| {
            let relaxed = clauses::without_ceiling(&gem.clauses).into_iter();
            let relaxed = relaxed.map(|(op, version)| format!("{op} {version}"));
            let versions = gem.versions.iter().join(",");
            let (line, name) = (gem.line, &gem.name);
            format!("{line}\t{name}\t{versions}\t{}\n", { relaxed }.join(","))
        });
        std::fs::write(dir.join("requirements"), requirements.collect::<String>())?;

        let mut cmd = self.command.clone();
        let mut set = |name: &str, value: &std::path::Path| {
            cmd.env
                .insert(name.into(), value.to_string_lossy().into_owned());
        };
        set("MISE_GEMFILE", gemfile);
        set("BUNDLE_GEMFILE", &dir.join("Gemfile"));
        set("BUNDLE_LOCKFILE", &lock);
        // Bundler looks for the project's configuration next to the Gemfile.
        let config = env.get("BUNDLE_APP_CONFIG").cloned().or_else(|| {
            let inherited = std::env::var("BUNDLE_APP_CONFIG").ok();
            inherited.filter(|_| !remove.contains("BUNDLE_APP_CONFIG"))
        });
        // An empty one is the project's directory itself.
        set(
            "BUNDLE_APP_CONFIG",
            &root.join(config.as_deref().unwrap_or(".bundle")),
        );
        cmd.args = vec![
            "lock".into(),
            format!("--lockfile={}", lock.display()),
            // As the update that follows does.
            "--conservative".into(),
            "--update".into(),
        ];
        cmd.args
            .extend(gems.iter().map(|gem| gem.name.clone()).unique());
        self.configure_age(&mut cmd);
        // Paths in the environment lead where they do for the project.
        let mut env = env.clone();
        env.remove("BUNDLE_APP_CONFIG");
        let execute = |cmd: &DepsCommand| -> Result<()> {
            let args = cmd.args.iter().map(String::as_str).collect_vec();
            let output = super::probe(cmd, &env, remove, root, &args)?;
            if !output.status.success() {
                let (stdout, stderr) = (&output.stdout, &output.stderr);
                let said = [stderr, stdout].map(|said| String::from_utf8_lossy(said));
                bail!(
                    "bundler could not resolve newer releases: {}",
                    said.iter().map(|said| said.trim()).join("\n").trim()
                );
            }
            Ok(())
        };
        self.update_locked_gems(&cmd, &lock, &execute).await?;
        let calls = std::fs::read_to_string(dir.join("calls"))
            .wrap_err("reading what Bundler read from the Gemfile")?;
        let calls = calls.lines().filter_map(Call::parse).collect();
        self.take_gem_fixes(&cmd, &lock, &execute).await?;
        Ok((std::fs::read_to_string(lock)?, calls))
    }
}

/// A gem with a requirement that Bundler read.
struct Call {
    line: usize,
    name: String,
    /// `relaxed`, `computed` or the file it is in.
    what: String,
}

impl Call {
    fn at(&self) -> (usize, String) {
        (self.line, self.name.clone())
    }

    fn parse(line: &str) -> Option<Self> {
        let (line, rest) = line.split_once('\t')?;
        let (name, what) = rest.split_once('\t')?;
        Some(Self {
            line: line.parse().ok()?,
            name: name.to_string(),
            what: what.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_strings_can_be_edited() {
        let text = r##"source "https://rubygems.org"
gem "rack", "~> 2.2" # keep
gem 'rake', '13.0.6'
  gem("minitest", ">= 5.1", "<5.20", require: false)
gem "bare", require: false
gem "pinned", "= 1.0" if ENV["CI"]
gem "computed", VERSION
gem "frozen", "~> 1.0".freeze
gem "list", ["~> 1.0"]
gem "joined", "~> #{MAJOR}"
gem "beta", "2.0.0.rc1"
gem "post", "= 1.0.post1"
gem "one", "1"; gem "two", "2"
gem "split",
  "~> 1.0"
# gem "commented", "1.0"
=begin
gem "hidden", "1.0"
=end
gemspec
gem "last", "1.0"
__END__
gem "data", "1.0"
"##;
        let found = gems(text);
        let summary = found.iter().map(|gem| {
            for clause in &gem.clauses {
                assert_eq!(text[clause.span.clone()], clause.version);
            }
            format!("{} {} {}", gem.line, gem.name, gem.versions.join(","))
        });
        assert_eq!(
            summary.collect_vec(),
            [
                "2 rack ~> 2.2",
                "3 rake 13.0.6",
                "4 minitest >= 5.1,<5.20",
                "5 bare ",
                "6 pinned = 1.0",
                "21 last 1.0",
            ]
        );
        assert_eq!(gems("gem 'a', '1.0'\r\n").len(), 1);
        // These can be in a string, where they do not end the code.
        for marker in ["__END__", "=begin"] {
            let text = format!("NOTE = <<~TEXT\r\n{marker}\r\nTEXT\r\ngem 'a', '1.0'\r\n");
            let found = gems(&text);
            assert_eq!((found.len(), found[0].line), (1, 4), "{marker}");
            assert_eq!(&text[found[0].clauses[0].span.clone()], "1.0");
        }
    }

    #[test]
    fn the_oldest_locked_release_counts_for_every_platform() {
        let packages = |versions: &[&str]| {
            let versions = versions.iter();
            versions
                .map(|version| ("demo".to_string(), version.to_string()))
                .collect()
        };
        let locked = |versions: &[&str]| locked(&packages(versions), "demo").map(|t| t.text);
        assert_eq!(
            locked(&["1.16.0-x86_64-linux", "1.16.0"]).unwrap(),
            "1.16.0"
        );
        assert_eq!(locked(&["1.10.0", "1.9.0-java"]).unwrap(), "1.9.0");
        assert_eq!(locked(&["2.0.0.rc1"]), None);
        assert_eq!(locked(&[]), None);
    }
}
