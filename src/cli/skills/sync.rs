use std::collections::BTreeSet;
use std::path::PathBuf;

use jdx_err::{Result, bail};

use super::agents_md::Outcome;
use crate::config::{Config, Settings};
use crate::file::display_path;
use crate::skills::{PlannedSync, Skill, SkillsScope, SkillsTarget, UnknownSkills, left_links};

/// Link skills where an agent looks for them
///
/// Writes one symlink per skill into DIR, named after the skill and pointing
/// at the directory of the tool version that is active here, at mise's
/// copy of a skill `[skills]` declares, or at the directory its `path:` or
/// `node_modules:` source leads to. DIR defaults to each directory of the
/// `skills.dirs` setting, or to the `skills.dir` setting, under the project
/// root: the directory of the nearest mise config. With both unset, that is
/// `.agents/skills` if it exists, then `.claude/skills` if it exists. When
/// neither exists, mise creates `.agents/skills` and a `.claude/skills` symlink
/// to it. Run it again after `mise use` changes a version and the links follow,
/// or set `skills.auto_sync` to have mise do that after every install and
/// `mise use`.
///
/// mise replaces only the links it made, which it records in
/// `.mise-skills.json` beside them, and removes them only with --prune or the
/// `skills.prune` setting.
/// A real directory or a link of your own at a skill's name is left alone and
/// reported.
///
/// Where that keeps out a skill `[skills]` declares, the command fails once
/// everything else is linked, and lists the paths in the way. For a skill that
/// comes with a tool it only warns.
///
/// A `[skills]` entry with `dirs` is linked only into those directories, and
/// --prune removes the links mise made for it in the others that sync links
/// into. --dir takes every skill.
///
/// An agent that loads no skills reads `AGENTS.md` instead. --agents-md adds
/// one line there that tells it the project uses mise and to run `mise status`
/// first.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        r###"mise skills sync"###,
        help = r###"Link skills into the project's skill directories (default .agents/skills)"###
    ),
    example(
        r###"mise skills sync --dir .agents/skills --prune"###,
        help = r###"Link into .agents/skills and remove links for skills that are no longer active"###
    ),
    example(
        r###"mise skills sync --global"###,
        help = r###"Link the skills of global tools and mise's own skill under your home directory"###
    ),
    example(
        r###"mise skills sync --agents-md"###,
        help = r###"Also add a line pointing agents at `mise status` to the project's AGENTS.md"###
    ),
    effect = "write"
)]
pub(super) struct SkillsSync {
    /// The directory to link skills into
    #[usage(long, value_hint = usage_rs::ValueHint::DirPath)]
    dir: Option<PathBuf>,

    /// Link into the skill directories under your home directory instead of the project's
    ///
    /// Those are `skills.global_dirs`, or else what a project would use. They
    /// take the skills of the tools the global config selects and mise's own
    /// skill, `mise`.
    #[usage(long, short, conflicts = "dir")]
    global: bool,

    /// Remove links mise made for skills that are no longer active
    #[usage(long)]
    prune: bool,

    /// Also add a line about mise to the project's AGENTS.md
    ///
    /// For agents that read `AGENTS.md` and load no skills. The line says the
    /// project uses mise for its tools, environment variables and tasks, and
    /// to run `mise status` before adding a version manager, an `.envrc`, or a
    /// Makefile target. It goes at the end of `AGENTS.md` in the project root,
    /// of `CLAUDE.md` when only that exists, or into a new `AGENTS.md` when
    /// neither does. A file that already mentions `mise status` is left alone,
    /// and nothing else in the file changes. A `CLAUDE.md` that links to
    /// `AGENTS.md` is written through, so the line appears once. Any other
    /// link, or a file with other hard links, is refused, and mise prints the
    /// line to add by hand.
    #[usage(long, conflicts = "global")]
    agents_md: bool,
}

impl SkillsSync {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        if self.agents_md {
            let root = config
                .project_root
                .clone()
                .map(Ok)
                .unwrap_or_else(std::env::current_dir)?;
            match super::agents_md::add_pointer(&root)? {
                Outcome::Added(path) => {
                    miseprintln!("added a line about `mise status` to {}", display_path(path))
                }
                Outcome::Created(path) => {
                    miseprintln!(
                        "created {} with a line about `mise status`",
                        display_path(path)
                    )
                }
                Outcome::Present(path) => {
                    miseprintln!("{} already mentions `mise status`", display_path(path))
                }
            }
        }
        let syncs = match (&self.dir, self.global) {
            (Some(dir), _) => vec![PlannedSync {
                target: SkillsTarget::at(dir.clone()),
                scope: SkillsScope::Active,
            }],
            // asking for the global skills gets those, whatever the project
            // shares the directory with
            (None, true) => crate::skills::global_targets()
                .into_iter()
                .map(|target| PlannedSync {
                    target,
                    scope: SkillsScope::Global,
                })
                .collect(),
            // A project's directory takes the project's own tools, and the
            // global ones go to --global, as auto_sync does. Where the two
            // would be the same directory, whether a project root is loaded or
            // not, it takes both.
            (None, false) => crate::skills::project_syncs(
                &config
                    .project_root
                    .clone()
                    .map(Ok)
                    .unwrap_or_else(std::env::current_dir)?,
            ),
        };
        let settings = Settings::get();
        let prune = self.prune || settings.skills.prune;
        let mut collected = vec![];
        let mut warned = BTreeSet::new();
        // some skill was there to link, and `dirs` kept it out of a directory
        let mut left_out = false;
        for sync in syncs {
            sync.target.prepare_alias();
            let start = crate::skills::sync_start();
            let skills = crate::skills::scoped_skills(&config, sync.scope).await?;
            for missing in &skills.missing {
                let missing = missing.to_string();
                if !warned.contains(&missing) {
                    warn!("{missing}");
                    warned.insert(missing);
                }
            }
            // `--dir` names the directory outright, so it takes every skill
            let all = skills.found.len();
            let (found, unknown, unusable) = match self.dir {
                Some(_) => (skills.found, skills.unknown, skills.unusable),
                None => (
                    crate::skills::skills_for(&sync.target, skills.found),
                    crate::skills::unknown_for(&sync.target, skills.unknown),
                    crate::skills::unknown_for(&sync.target, skills.unusable),
                ),
            };
            left_out |= found.len() < all;
            if !prune {
                let dir = &sync.target.dir;
                for link in left_links(dir, &unusable, &found, &unknown, &skills.unread) {
                    warn!(
                        "agents still use {}, which an earlier sync linked; `mise skills sync --prune` removes it",
                        display_path(link)
                    );
                }
            }
            collected.push((sync.target, found, unknown, skills.unread, start));
        }
        if !prune && collected.iter().all(|(_, skills, ..)| skills.is_empty()) {
            if left_out {
                miseprintln!("no skills for these directories, going by `dirs`; nothing to link");
            } else if warned.is_empty() {
                miseprintln!("no skills declared by the active tools or [skills]; nothing to link");
            } else {
                miseprintln!("no skills installed; nothing to link");
            }
            for (target, _, unknown, unread, start) in &collected {
                keep_links(target, unknown, unread, *start);
            }
            return Ok(());
        }
        let several = collected.len() > 1;
        let mut done: Vec<PathBuf> = vec![];
        let mut failed = vec![];
        let mut occupied = vec![];
        for (target, skills, unknown, unread, start) in collected {
            // two entries of `skills.dirs` can name one directory through a
            // link. After one that failed, the other is still tried.
            if done
                .iter()
                .any(|dir| crate::skills::same_dir(dir, &target.dir))
            {
                continue;
            }
            if skills.is_empty() && !prune {
                keep_links(&target, &unknown, &unread, start);
                continue;
            }
            match sync_one(&target, &skills, &unknown, &unread, prune, start) {
                Ok(paths) => {
                    done.push(target.dir.clone());
                    occupied.extend(paths.iter().map(display_path));
                }
                // the other directories are still synced
                Err(err) if several => {
                    let dir = display_path(&target.dir);
                    warn!("could not sync skills into {dir}: {err:#}");
                    failed.push(dir);
                }
                Err(err) => return Err(err),
            }
        }
        let mut problems = vec![];
        if !failed.is_empty() {
            problems.push(format!("could not sync skills into {}", failed.join(", ")));
        }
        if !occupied.is_empty() {
            problems.push(format!(
                "could not link skills declared in [skills], as something mise did not make is at {}; move it away and run `mise skills sync` again",
                occupied.join(", ")
            ));
        }
        if !problems.is_empty() {
            bail!("{}", problems.join("\n"));
        }
        Ok(())
    }
}

/// With nothing to link and nothing to prune, record the links that stay because
/// their skills are not known now, so that a sync that started before this one
/// does not remove them.
fn keep_links(target: &SkillsTarget, unknown: &[UnknownSkills], unread: &[PathBuf], start: u64) {
    // A prior sync may have published the alias before Git's excludes
    // were writable. Finish its registration even with no skills to link.
    if let Err(err) = target.link_alias() {
        warn!("could not update .claude/skills: {err}");
    }
    if unknown.is_empty() && unread.is_empty() {
        return;
    }
    let dir = &target.dir;
    let roots = crate::skills::link_roots();
    if let Err(err) = crate::skills::sync_skills(target, &[], unknown, unread, &roots, false, start)
    {
        debug!(
            "could not record the links in {}: {err:#}",
            display_path(dir)
        );
    }
}

/// Link `skills` into one directory and say what changed. Returns the paths where
/// something else keeps a declared skill out.
fn sync_one(
    target: &SkillsTarget,
    skills: &[Skill],
    unknown: &[UnknownSkills],
    unread: &[PathBuf],
    prune: bool,
    start: u64,
) -> Result<Vec<PathBuf>> {
    let dir = &target.dir;
    let roots = crate::skills::link_roots();
    let report = crate::skills::sync_skills(target, skills, unknown, unread, &roots, prune, start)?;
    if let Err(err) = target.link_alias() {
        warn!("could not update .claude/skills: {err}");
    }
    for name in &report.linked {
        let skill = skills.iter().find(|s| &s.name == name);
        miseprintln!(
            "linked {} -> {}",
            display_path(dir.join(name)),
            skill.map(|s| display_path(&s.path)).unwrap_or_default()
        );
    }
    for name in &report.pruned {
        miseprintln!("removed {}", display_path(dir.join(name)));
    }
    for (name, why) in &report.skipped {
        warn!("skipped {name}: {why}");
    }
    if report.linked.is_empty() && report.pruned.is_empty() {
        miseprintln!(
            "{} skill(s) already linked in {}",
            report.unchanged.len(),
            display_path(dir)
        );
    }
    Ok(report.occupied)
}
