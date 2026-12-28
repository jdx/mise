//! Oracle for the order in which `mise run` starts tasks, and which tasks it
//! starts. It checks the real binary's runs of generated task graphs against
//! a model of the rules in `docs/tasks/architecture.md`, `task-configuration.md`
//! and `running-tasks.md`. It owns the scheduling in `src/task/deps.rs`,
//! `src/task/task_scheduler.rs` and the task loop of `src/cli/run.rs`.
//!
//! ```text
//! mise run test        # test depends on lint and build, lint on build
//!                      # → build runs once; lint and test start after it ends
//! mise run integration # integration has wait_for = ["start"]
//!                      # → runs only integration
//! mise run start ::: integration
//!                      # → start ends before integration starts
//! mise run deploy      # build, a dependency of deploy, fails
//!                      # → deploy and its cleanup never start; exit ≠ 0
//! mise run deploy      # deploy fails; cleanup → notify → audit is its post chain
//!                      # → all three run, in order, after deploy; exit ≠ 0
//! ```
//!
//! When `deploy` fails, mise stops the run, but its cleanup chain is owed in
//! full: why would `audit`, three `depends_post` links away, be any less owed
//! than `cleanup`? The stop happens while `cleanup` has not started yet, so
//! whatever decides which tasks survive the stop has to look past the tasks
//! that have started, to the cleanup tasks that will.
//!
//! Three parts decide every run. The *closure*: the tasks the named tasks
//! reach through `depends` and `depends_post`; `wait_for` adds nothing. The
//! *barriers*: a task starts after its `depends` and the `wait_for` tasks in
//! the run have ended, and a cleanup task, with its own dependencies, starts
//! after its owner has ended. The *stop*: without `--continue-on-error`, a
//! failure keeps every task whose dependency failed from starting, but not
//! the cleanup that started tasks are owed.
//!
//! Law 1, needed tasks run and nothing else: for every graph and named tasks,
//! with no failure or with `-c`, a task runs if and only if the closure holds
//! it, a task reached only through `depends` runs exactly once ("When several
//! tasks share a dependency, it runs once"), and the run exits 0 exactly when
//! no task failed. Law 2, `depends` finish first: every start of a task comes
//! after an end of each of its `depends`, and without `-c` a task whose
//! dependency failed never starts, cleanup tasks included ("A
//! post-dependency's own `depends` work like any other"). Law 3, `wait_for`
//! only orders: in a run that is not stopping, a task starts after each
//! `wait_for` task in the closure has ended. Law 4, cleanup follows its owner: in a run that is not
//! stopping, after each run of a task, each of its `depends_post` tasks and
//! their own dependencies start, and in any run a task the named tasks reach
//! only through `depends_post` starts only after one of its owners started, by the
//! log or, for an owner the stop can have killed before it logged its start, by
//! the model (see the limits).
//! Law 5, a failing run finishes its cleanup:
//! when the run stops, every task that started is still owed law 4's cleanup
//! at any depth, whether it passed, failed or was cancelled; the stop does not
//! kill that cleanup, which runs to its end; and the run exits non-zero
//! ("That cleanup starts as usual and runs to its end, even when another task
//! fails while it runs"). A cleanup task is not owed when one of its own dependencies
//! fails, since law 2 keeps it from starting.
//!
//! The model reads only the graph: the closure, which tasks are reached
//! through a `depends_post` link, and each task's dependency closure. The
//! generator draws graphs of two to seven tasks with random edges, failures,
//! sleeps, named tasks, `--jobs` and `-c`, and drops an edge that would make
//! the ordering rules contradict each other, so every history has an answer.
//! The driver writes the graph as a `mise.toml` whose tasks append `S <task>`
//! and `E <task>` to one log, runs `mise run`, and reads the log: the order of
//! starts and ends, and the exit status. A task killed by the stop has a start
//! and no end.
//!
//! Limits. The driver cannot see the moment mise notices a failure, so it
//! does not check that no unrelated task starts in the window right after it.
//! Nor can it see a task that mise started and the stop killed before its shell
//! logged the start: that task is owed its cleanup, which then runs with no
//! owner in the log. Law 4 accepts such cleanup only after a failure ended, and
//! only for an owner that could have been running when the stop came
//! (`stop_explains`); when an owner it accepts never started, the
//! wrong cleanup goes unseen, and so does cleanup that is missing for an owner
//! killed this way.
//! How many times a task runs when it is reached both through `depends` and
//! through a `depends_post` link is decided only for a task its owner lists
//! in both, which runs twice and has a constructed test; for the other
//! overlaps (today `x` and its cleanup `p` sharing a dependency `d` run `d`
//! twice) law 1 counts runs only for tasks reached through `depends` alone, and the generator never makes a
//! task its owner's dependency and its cleanup's dependency at once. Whether
//! `wait_for` also waits for the cleanup of the task it names is not decided,
//! and the generator never points `wait_for` at a task that runs as cleanup.
//! The `jobs` ceiling, arguments, `env`, patterns, tags and monorepo paths
//! are not generated.

#![cfg(unix)]

use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::test_runner::Config;

#[derive(Clone, Debug, Default)]
struct TaskSpec {
    fail: bool,
    sleep_ms: u16,
    depends: Vec<usize>,
    depends_post: Vec<usize>,
    wait_for: Vec<usize>,
    /// Before it ends, the task waits until this mark of this task is in the
    /// log. Only the constructed histories set it, to pin events to a moment.
    end_after: Option<(Mark, usize)>,
    /// The task logs its end when SIGTERM stops it, which shows when mise's
    /// failure kill reached it. Only the constructed histories set it.
    logs_end_on_term: bool,
    /// The task's shell marks that it runs with a file of its own, then waits for
    /// the stop to kill it before it logs its start. Only the constructed
    /// histories set it.
    killed_before_log: bool,
    /// Before it ends, the task waits until the shell of this
    /// `killed_before_log` task runs. Only the constructed histories set it.
    end_after_shell_of: Option<usize>,
}

#[derive(Clone, Debug)]
struct History {
    tasks: Vec<TaskSpec>,
    named: Vec<usize>,
    continue_on_error: bool,
    jobs: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Start,
    End,
}

#[derive(Debug)]
struct Observation {
    events: Vec<(Mark, usize)>,
    success: bool,
}

const LAW1: &str = "law 1: needed tasks run, and nothing else";
const LAW2: &str = "law 2: depends finish first";
const LAW3: &str = "law 3: wait_for only orders";
const LAW4: &str = "law 4: cleanup follows its owner";
const LAW5: &str = "law 5: a failing run finishes its cleanup";

#[derive(Debug)]
struct Violation {
    law: &'static str,
    detail: String,
}

fn name(t: usize) -> String {
    format!("t{t}")
}

// ---------------------------------------------------------------------------
// Model: what the graph alone says, without running mise.
// ---------------------------------------------------------------------------

/// The tasks a task needs before it can start, at any depth, not counting itself.
fn depends_closure(h: &History, t: usize) -> BTreeSet<usize> {
    let mut seen = BTreeSet::new();
    let mut stack = h.tasks[t].depends.clone();
    while let Some(d) = stack.pop() {
        if d != t && seen.insert(d) {
            stack.extend(h.tasks[d].depends.iter().copied());
        }
    }
    seen
}

/// Whether nothing the task depends on fails, so that law 2 lets it start
/// without `-c`.
fn dependencies_pass(h: &History, t: usize) -> bool {
    depends_closure(h, t).iter().all(|&d| !h.tasks[d].fail)
}

struct Model {
    /// The closure: reached from the named tasks through depends and depends_post.
    reached: Vec<bool>,
    /// Reached through at least one depends_post link.
    reached_as_cleanup: Vec<bool>,
    /// Reached through depends alone, so it needs no owner to start.
    reached_directly: Vec<bool>,
}

fn model(h: &History) -> Model {
    let n = h.tasks.len();
    let mut seen = vec![[false; 2]; n];
    let mut queue: VecDeque<(usize, bool)> = h.named.iter().map(|&t| (t, false)).collect();
    while let Some((t, via_post)) = queue.pop_front() {
        if std::mem::replace(&mut seen[t][via_post as usize], true) {
            continue;
        }
        for &d in &h.tasks[t].depends {
            queue.push_back((d, via_post));
        }
        for &p in &h.tasks[t].depends_post {
            queue.push_back((p, true));
        }
    }
    Model {
        reached: seen.iter().map(|s| s[0] || s[1]).collect(),
        reached_as_cleanup: seen.iter().map(|s| s[1]).collect(),
        reached_directly: seen.iter().map(|s| s[0]).collect(),
    }
}

/// Whether `t` is `owner`'s cleanup or something that cleanup depends on.
fn is_cleanup_of(h: &History, t: usize, owner: usize) -> bool {
    h.tasks[owner]
        .depends_post
        .iter()
        .any(|&p| p == t || depends_closure(h, p).contains(&t))
}

/// Whether, in a stopping run, a run of `t` that is not cleanup may have passed
/// before the event at `at`.
///
/// The stop kills only a run that is not cleanup, so a start with no end is that
/// run, and it did not pass. A task runs at most once as cleanup, after all its
/// owners, so when an owner started, one of the logged runs is that cleanup.
fn may_have_passed_before(
    h: &History,
    starts: &[Vec<usize>],
    ends: &[Vec<usize>],
    t: usize,
    at: usize,
) -> bool {
    let owed_as_cleanup = dependencies_pass(h, t)
        && (0..h.tasks.len()).any(|o| !starts[o].is_empty() && is_cleanup_of(h, t, o));
    !h.tasks[t].fail
        && starts[t].len() == ends[t].len()
        && ends[t].len() > usize::from(owed_as_cleanup)
        && ends[t].iter().any(|&e| e < at)
}

/// Whether one stop explains all the `orphans`, the starts of cleanup with no
/// owner in the log: it killed owners that mise had started, but whose shells had
/// not logged their start yet.
///
/// The stop is the moment mise noticed the first failure, somewhere between the
/// event `first_failure_end` and the first orphan. Cleanup of a task that failed or
/// was killed comes after it too. At that moment, all that the unlogged owners
/// depend on or wait for had passed, and each of them held a job. So did the task
/// that failed, which had logged its end, and each run in progress. No unlogged
/// owner was cleanup, which the stop leaves running. An owner that did log a start
/// is judged by the log: its cleanup waits for every run of it.
fn stop_explains(
    h: &History,
    m: &Model,
    starts: &[Vec<usize>],
    ends: &[Vec<usize>],
    first_failure_end: usize,
    orphans: &[(usize, usize)],
) -> bool {
    let n = h.tasks.len();
    let stopped_or_failed =
        |o: usize| !starts[o].is_empty() && (h.tasks[o].fail || starts[o].len() > ends[o].len());
    // Of a normal run and a cleanup run of one task, the stop comes before the later start.
    let cleanup_starts = (0..n)
        .filter(|&t| dependencies_pass(h, t))
        .filter(|&t| (0..n).any(|o| stopped_or_failed(o) && is_cleanup_of(h, t, o)))
        .filter_map(|t| starts[t].last().copied());
    let last = orphans.iter().map(|&(_, s)| s).chain(cleanup_starts).min();
    let before = |marks: &[Vec<usize>], at| marks.iter().flatten().filter(|&&i| i < at).count();
    let may_be_unlogged = |o: usize, at| {
        let spec = &h.tasks[o];
        m.reached_directly[o]
            && starts[o].is_empty()
            && spec
                .depends
                .iter()
                .chain(spec.wait_for.iter().filter(|&&w| m.reached[w]))
                .all(|&d| may_have_passed_before(h, starts, ends, d, at))
    };
    last.is_some_and(|last| {
        (first_failure_end + 1..=last).any(|at| {
            let in_progress = before(starts, at) - before(ends, at);
            let candidates: Vec<usize> = (0..n).filter(|&o| may_be_unlogged(o, at)).collect();
            // Some of them, few enough for the jobs left, own all the orphans.
            (0u32..1 << candidates.len()).any(|chosen| {
                in_progress + 1 + chosen.count_ones() as usize <= usize::from(h.jobs)
                    && orphans.iter().all(|&(t, _)| {
                        candidates
                            .iter()
                            .enumerate()
                            .any(|(i, &o)| chosen & (1 << i) != 0 && is_cleanup_of(h, t, o))
                    })
            })
        })
    })
}

// ---------------------------------------------------------------------------
// Check: compare one observed run with the model, law by law.
// ---------------------------------------------------------------------------

fn check(h: &History, obs: &Observation) -> Result<(), Violation> {
    let n = h.tasks.len();
    let m = model(h);
    let mut starts = vec![Vec::new(); n];
    let mut ends = vec![Vec::new(); n];
    for (i, &(mark, t)) in obs.events.iter().enumerate() {
        match mark {
            Mark::Start => starts[t].push(i),
            Mark::End => ends[t].push(i),
        }
    }
    let failure_started = (0..n).any(|t| h.tasks[t].fail && !starts[t].is_empty());
    let stopping = failure_started && !h.continue_on_error;
    let fail = |law, detail: String| Err(Violation { law, detail });

    // Law 1.
    for t in 0..n {
        if !m.reached[t] && !starts[t].is_empty() {
            return fail(
                LAW1,
                format!("{} ran, but nothing named reaches it", name(t)),
            );
        }
    }
    if !stopping {
        for t in 0..n {
            let runs = starts[t].len();
            if m.reached[t] && runs == 0 {
                return fail(LAW1, format!("{} is needed but never ran", name(t)));
            }
            if m.reached[t] && !m.reached_as_cleanup[t] && runs != 1 {
                return fail(LAW1, format!("{} ran {runs} times, expected once", name(t)));
            }
            if ends[t].len() != runs {
                return fail(
                    LAW1,
                    format!(
                        "{} started {runs} times but ended {} times",
                        name(t),
                        ends[t].len()
                    ),
                );
            }
        }
        if obs.success == failure_started {
            return fail(
                LAW1,
                format!(
                    "exit success = {}, but a task failed = {failure_started}",
                    obs.success
                ),
            );
        }
    } else if obs.success {
        return fail(LAW5, "a task failed, but the run exited 0".into());
    }

    // Law 2.
    for t in 0..n {
        for &s in &starts[t] {
            for &d in &h.tasks[t].depends {
                if !ends[d].iter().any(|&e| e < s) {
                    return fail(
                        LAW2,
                        format!(
                            "{} started before its dependency {} ended",
                            name(t),
                            name(d)
                        ),
                    );
                }
                if h.tasks[d].fail && !h.continue_on_error {
                    return fail(
                        LAW2,
                        format!(
                            "{} started although its dependency {} failed",
                            name(t),
                            name(d)
                        ),
                    );
                }
            }
        }
    }

    // Law 3.
    if !stopping {
        for t in 0..n {
            for &s in &starts[t] {
                for &w in h.tasks[t].wait_for.iter().filter(|&&w| m.reached[w]) {
                    if !ends[w].iter().any(|&e| e < s) {
                        return fail(
                            LAW3,
                            format!(
                                "{} started before {}, which it waits for, ended",
                                name(t),
                                name(w)
                            ),
                        );
                    }
                }
            }
        }
    }

    // Law 4: each start of a task reached only as cleanup follows a run of one
    // of its owners: after that run's end, or, for a run with no end, which only
    // the stop can kill, after the end of the failure that stopped the run. That
    // run is missing from the log when the stop killed it before it logged its start.
    let first_failure_end = (0..n)
        .filter(|&t| h.tasks[t].fail)
        .flat_map(|t| ends[t].iter().copied())
        .min();
    let mut orphans = Vec::new();
    for t in (0..n).filter(|&t| !m.reached_directly[t]) {
        for &s in &starts[t] {
            let owned = (0..n).any(|owner| {
                is_cleanup_of(h, t, owner)
                    && starts[owner].iter().any(|&o| {
                        o < s
                            && match ends[owner].iter().find(|&&e| e > o) {
                                Some(&e) => e < s,
                                None => first_failure_end.is_some_and(|f| f < s),
                            }
                    })
            });
            if !owned {
                orphans.push((t, s));
            }
        }
    }
    let explained = first_failure_end
        .is_some_and(|f| stopping && stop_explains(h, &m, &starts, &ends, f, &orphans));
    if let Some(&(t, _)) = orphans.first()
        && !explained
    {
        return fail(
            LAW4,
            format!(
                "{} ran as cleanup, but not after a run of one of its owners",
                name(t)
            ),
        );
    }

    // Laws 4 and 5: the cleanup owed to every run that started.
    let law = if stopping { LAW5 } else { LAW4 };
    for owner in 0..n {
        for &s in &starts[owner] {
            // A killed run has no end: its cleanup is owed after its start.
            let ended = ends[owner].iter().copied().find(|&e| e > s).unwrap_or(s);
            for &p in &h.tasks[owner].depends_post {
                let mut owed: Vec<usize> = depends_closure(h, p).into_iter().collect();
                owed.push(p);
                for t in owed {
                    if !h.continue_on_error && !dependencies_pass(h, t) {
                        continue;
                    }
                    let via = if t == p {
                        String::new()
                    } else {
                        format!(", via {}", name(p))
                    };
                    let after: Vec<usize> =
                        starts[t].iter().copied().filter(|&st| st > ended).collect();
                    if after.is_empty() {
                        return fail(
                            law,
                            format!(
                                "{} is owed after {} ended (it is {}'s cleanup{via}), but did not start after it",
                                name(t),
                                name(owner),
                                name(owner),
                            ),
                        );
                    }
                    // A run that ended, rather than one the stop killed.
                    if !after.iter().any(|&st| ends[t].iter().any(|&e| e > st)) {
                        return fail(
                            law,
                            format!(
                                "{} is owed after {} ended (it is {}'s cleanup{via}), but was stopped before it ended",
                                name(t),
                                name(owner),
                                name(owner),
                            ),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Driver: write the graph as a mise.toml, run the real binary, read the log.
// ---------------------------------------------------------------------------

/// The event log, relative to the project: tasks run there, and a relative
/// name needs no quoting whatever the temporary directory is called.
const LOG: &str = "events.log";

/// The file a `killed_before_log` task creates once its shell runs.
fn shell_file(t: usize) -> String {
    format!("{}.shell", name(t))
}

fn mise_toml(h: &History) -> String {
    let list = |xs: &[usize]| {
        xs.iter()
            .map(|&t| format!("\"{}\"", name(t)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut toml = String::new();
    for (t, spec) in h.tasks.iter().enumerate() {
        let n = name(t);
        let code = u8::from(spec.fail);
        let secs = f64::from(spec.sleep_ms) / 1000.0;
        let mut wait = spec
            .end_after
            .map(|(mark, w)| {
                let mark = if mark == Mark::Start { "S" } else { "E" };
                format!(
                    " until grep -qx '{mark} {}' {LOG}; do sleep 0.01; done;",
                    name(w)
                )
            })
            .unwrap_or_default();
        if let Some(w) = spec.end_after_shell_of {
            let file = shell_file(w);
            write!(wait, " until [ -e {file} ]; do sleep 0.01; done;").unwrap();
        }
        let before_log = if spec.killed_before_log {
            format!(": > {}; sleep 20; ", shell_file(t))
        } else {
            String::new()
        };
        // `sleep & wait` lets the trap run as soon as the signal arrives.
        let (trap, sleep) = if spec.logs_end_on_term {
            (
                format!("trap 'echo E {n} >> {LOG}; exit 143' TERM; "),
                format!("sleep {secs:.3} & wait $!;"),
            )
        } else {
            (String::new(), format!("sleep {secs:.3};"))
        };
        writeln!(toml, "[tasks.{n}]").unwrap();
        writeln!(
            toml,
            "run = \"{trap}{before_log}printf 'S {n}\\\\n' >> {LOG}; {sleep}{wait} printf 'E {n}\\\\n' >> {LOG}; exit {code}\""
        )
        .unwrap();
        for (key, xs) in [
            ("depends", &spec.depends),
            ("depends_post", &spec.depends_post),
            ("wait_for", &spec.wait_for),
        ] {
            if !xs.is_empty() {
                writeln!(toml, "{key} = [{}]", list(xs)).unwrap();
            }
        }
    }
    toml
}

fn command_line(h: &History) -> Vec<String> {
    let mut args = vec!["run".to_string(), "--jobs".to_string(), h.jobs.to_string()];
    if h.continue_on_error {
        args.push("--continue-on-error".into());
    }
    for (i, &t) in h.named.iter().enumerate() {
        if i > 0 {
            args.push(":::".into());
        }
        args.push(name(t));
    }
    args
}

fn run(h: &History) -> Observation {
    let root = tempfile::tempdir().expect("temp dir");
    let dir = |p: &str| {
        let d = root.path().join(p);
        fs::create_dir_all(&d).unwrap();
        d
    };
    let project = dir("project");
    fs::write(project.join("mise.toml"), mise_toml(h)).unwrap();
    let out = fs::File::create(root.path().join("output")).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_mise"))
        .args(command_line(h))
        .current_dir(&project)
        .env_clear()
        // Tasks need only `sh`, `printf` and `sleep`. The caller's PATH could put
        // wrappers in front of them and slow every spawn.
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", dir("home"))
        .env("MISE_DATA_DIR", dir("data"))
        .env("MISE_CACHE_DIR", dir("cache"))
        .env("MISE_STATE_DIR", dir("state"))
        .env("MISE_CONFIG_DIR", dir("config"))
        .env("MISE_SYSTEM_DIR", dir("system"))
        .env("MISE_CEILING_PATHS", root.path())
        .env("MISE_TRUSTED_CONFIG_PATHS", root.path())
        .env("MISE_YES", "1")
        .stdin(Stdio::null())
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .expect("spawn mise");
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            stop(&mut child);
            panic!("mise run hung for 60s on:\n{}", mise_toml(h));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let events = fs::read_to_string(project.join(LOG))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let (mark, task) = line.split_once(' ').expect("log line");
            let mark = if mark == "S" { Mark::Start } else { Mark::End };
            (mark, task[1..].parse().expect("task index"))
        })
        .collect();
    Observation {
        events,
        success: status.success(),
    }
}

/// Stop a hung `mise` and the tasks it started, then reap it. SIGTERM lets mise
/// take down its tasks, which run in process groups of their own. If mise does
/// not exit, its children, which can only be its task shells while it lives,
/// are killed with their groups, and then mise.
fn stop(child: &mut std::process::Child) {
    use nix::sys::signal::{SIGKILL, SIGTERM, kill, killpg};
    use nix::unistd::Pid;
    let _ = kill(Pid::from_raw(child.id() as i32), SIGTERM);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // POSIX `ps`, rather than `pgrep`, which POSIX does not require.
    let table = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    let children = table.lines().filter_map(|line| {
        let mut cols = line.split_whitespace().map(str::parse::<i32>);
        match (cols.next(), cols.next()) {
            (Some(Ok(pid)), Some(Ok(ppid))) if ppid == child.id() as i32 => Some(pid),
            _ => None,
        }
    });
    for pid in children {
        let pid = Pid::from_raw(pid);
        if killpg(pid, SIGKILL).is_err() {
            let _ = kill(pid, SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn event_names(obs: &Observation) -> String {
    obs.events
        .iter()
        .map(|&(mark, t)| format!("{}{}", if mark == Mark::Start { "S" } else { "E" }, name(t)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run the history and check it against the laws; returns the run for
/// assertions of its own.
fn assert_laws(h: &History) -> Observation {
    let obs = run(h);
    if let Err(v) = check(h, &obs) {
        panic!(
            "{}: {}\n\nmise {}\n\n{}\nevents: {}\nexit success: {}",
            v.law,
            v.detail,
            command_line(h).join(" "),
            mise_toml(h),
            event_names(&obs),
            obs.success
        );
    }
    obs
}

/// The index in `obs` of the first `mark` of task `t`.
fn first(obs: &Observation, mark: Mark, t: usize) -> Option<usize> {
    obs.events.iter().position(|&e| e == (mark, t))
}

// ---------------------------------------------------------------------------
// Histories: generated graphs, and constructed ones for the edges.
// ---------------------------------------------------------------------------

/// Edges are drawn as bitmasks over the task indexes: bit `j` links to task `j`.
#[derive(Clone, Debug)]
struct RawTask {
    fail: bool,
    sleep_ms: u16,
    depends: u8,
    depends_post: u8,
    wait_for: u8,
}

/// `before[a]` holds `b` when the rules put an end of `a` before a start of
/// `b`: a dependency before its dependent, a waited-for task before the
/// waiter, and an owner before its cleanup and the cleanup's own dependencies.
/// A cycle there is a graph no run can satisfy, so the generator refuses the
/// edge that would close it. That also keeps out a task that is its owner's
/// dependency and its cleanup's dependency at once, which is not decided.
fn orderable(tasks: &[TaskSpec]) -> bool {
    let n = tasks.len();
    let probe = History {
        tasks: tasks.to_vec(),
        named: vec![],
        continue_on_error: false,
        jobs: 1,
    };
    let mut before = vec![BTreeSet::new(); n];
    for (t, spec) in tasks.iter().enumerate() {
        for &d in spec.depends.iter().chain(&spec.wait_for) {
            before[d].insert(t);
        }
        for &p in &spec.depends_post {
            before[t].insert(p);
            before[t].extend(depends_closure(&probe, p));
        }
    }
    let mut indegree = vec![0; n];
    for b in &before {
        for &t in b {
            indegree[t] += 1;
        }
    }
    let mut ready: Vec<usize> = (0..n).filter(|&t| indegree[t] == 0).collect();
    let mut done = 0;
    while let Some(t) = ready.pop() {
        done += 1;
        for &u in &before[t] {
            indegree[u] -= 1;
            if indegree[u] == 0 {
                ready.push(u);
            }
        }
    }
    done == n && (0..n).all(|t| !before[t].contains(&t))
}

#[derive(Clone, Copy)]
enum Edge {
    Depends,
    DependsPost,
    WaitFor,
}

/// Add the edge `t → j`, unless it would leave the graph with no possible order.
fn try_add(tasks: &mut [TaskSpec], t: usize, j: usize, edge: Edge) {
    fn edges(spec: &mut TaskSpec, edge: Edge) -> &mut Vec<usize> {
        match edge {
            Edge::Depends => &mut spec.depends,
            Edge::DependsPost => &mut spec.depends_post,
            Edge::WaitFor => &mut spec.wait_for,
        }
    }
    edges(&mut tasks[t], edge).push(j);
    if !orderable(tasks) {
        edges(&mut tasks[t], edge).pop();
    }
}

fn build(raw: Vec<RawTask>, named: Vec<usize>, continue_on_error: bool, jobs: u8) -> History {
    let n = raw.len();
    let mut tasks: Vec<TaskSpec> = raw
        .iter()
        .map(|r| TaskSpec {
            fail: r.fail,
            sleep_ms: r.sleep_ms,
            ..TaskSpec::default()
        })
        .collect();
    let bits = |mask: u8, t: usize| (0..n).filter(move |&j| j != t && mask & (1 << j) != 0);
    for (t, r) in raw.iter().enumerate() {
        for j in bits(r.depends, t).filter(|&j| j < t) {
            try_add(&mut tasks, t, j, Edge::Depends);
        }
    }
    for (t, r) in raw.iter().enumerate() {
        for j in bits(r.depends_post, t) {
            try_add(&mut tasks, t, j, Edge::DependsPost);
        }
    }
    // wait_for never names a task that runs as cleanup: see the limits.
    let probe = History {
        tasks: tasks.clone(),
        named: vec![],
        continue_on_error,
        jobs,
    };
    let mut cleanup = BTreeSet::new();
    for spec in &tasks {
        for &p in &spec.depends_post {
            cleanup.insert(p);
            cleanup.extend(depends_closure(&probe, p));
        }
    }
    for (t, r) in raw.iter().enumerate() {
        for j in bits(r.wait_for, t).filter(|j| *j < t && !cleanup.contains(j)) {
            try_add(&mut tasks, t, j, Edge::WaitFor);
        }
    }
    let mut seen = BTreeSet::new();
    let named = named.into_iter().filter(|&t| seen.insert(t)).collect();
    History {
        tasks,
        named,
        continue_on_error,
        jobs,
    }
}

fn raw_task() -> impl Strategy<Value = RawTask> {
    // Two masks ANDed together keep about a quarter of the edges, and shrink to none.
    let sparse = || (any::<u8>(), any::<u8>()).prop_map(|(a, b)| a & b);
    (
        prop::bool::weighted(0.15),
        0u16..40,
        sparse(),
        sparse(),
        sparse(),
    )
        .prop_map(
            |(fail, sleep_ms, depends, depends_post, wait_for)| RawTask {
                fail,
                sleep_ms,
                depends,
                depends_post,
                wait_for,
            },
        )
}

fn history() -> impl Strategy<Value = History> {
    (2usize..=7)
        .prop_flat_map(|n| {
            (
                prop::collection::vec(raw_task(), n),
                prop::collection::vec(0..n, 1..=2),
                prop::bool::weighted(0.25),
                1u8..=6,
            )
        })
        .prop_map(|(raw, named, coe, jobs)| build(raw, named, coe, jobs))
}

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(24)
}

proptest! {
    #![proptest_config(Config { cases: cases(), failure_persistence: None, max_shrink_iters: 200, max_shrink_time: 60_000, ..Config::default() })]

    #[test]
    fn generated_task_graphs_follow_the_laws(h in history()) {
        // Nextest stops this test at 300s (see .config/nextest.toml). A run can
        // take 60s to time out and 10s to stop, so after 200s no case or shrink
        // candidate starts: it counts as passing, and proptest reports the
        // failure it already has instead of being cut off.
        static STARTED: OnceLock<Instant> = OnceLock::new();
        if STARTED.get_or_init(Instant::now).elapsed() > Duration::from_secs(200) {
            return Ok(());
        }
        assert_laws(&h);
    }
}

/// One task of a constructed history: `(fail, sleep_ms, depends, depends_post, wait_for)`.
type Node<'a> = (bool, u16, &'a [usize], &'a [usize], &'a [usize]);

/// A constructed history.
fn graph(tasks: &[Node], named: &[usize], continue_on_error: bool) -> History {
    History {
        tasks: tasks
            .iter()
            .map(|&(fail, sleep_ms, d, p, w)| TaskSpec {
                fail,
                sleep_ms,
                depends: d.to_vec(),
                depends_post: p.to_vec(),
                wait_for: w.to_vec(),
                end_after: None,
                logs_end_on_term: false,
                killed_before_log: false,
                end_after_shell_of: None,
            })
            .collect(),
        named: named.to_vec(),
        continue_on_error,
        jobs: 4,
    }
}

const NONE: &[usize] = &[];

/// deploy (t0) fails; its cleanup chain is t1 → t2 → t3.
fn failing_owner_with_a_cleanup_chain() -> History {
    graph(
        &[
            (true, 0, NONE, &[1], NONE),
            (false, 0, NONE, &[2], NONE),
            (false, 0, NONE, &[3], NONE),
            (false, 0, NONE, NONE, NONE),
        ],
        &[0],
        false,
    )
}

#[test]
fn a_failing_task_gets_its_whole_cleanup_chain() {
    // Whether the second link ran used to depend on timing: try it several times.
    for _ in 0..5 {
        assert_laws(&failing_owner_with_a_cleanup_chain());
    }
}

#[test]
fn a_cancelled_task_gets_its_whole_cleanup_chain() {
    // t0 fails once t1 has started, while t1 still runs; t1's cleanup chain
    // is t2 → t3.
    let mut h = graph(
        &[
            (true, 0, NONE, NONE, NONE),
            (false, 3000, NONE, &[2], NONE),
            (false, 0, NONE, &[3], NONE),
            (false, 0, NONE, NONE, NONE),
        ],
        &[0, 1],
        false,
    );
    h.tasks[0].end_after = Some((Mark::Start, 1));
    for _ in 0..3 {
        let obs = assert_laws(&h);
        assert!(
            first(&obs, Mark::Start, 1).is_some() && first(&obs, Mark::End, 1).is_none(),
            "t1 was not cancelled: {}",
            event_names(&obs)
        );
    }
}

#[test]
fn a_task_killed_before_it_logs_its_start_gets_its_cleanup() {
    // t0 fails once t1's shell runs, which the stop kills before it logs t1's
    // start; t1's cleanup is t2.
    let mut h = graph(
        &[
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, &[2], NONE),
            (false, 0, NONE, NONE, NONE),
        ],
        &[0, 1],
        false,
    );
    h.tasks[0].end_after_shell_of = Some(1);
    h.tasks[1].killed_before_log = true;
    for _ in 0..3 {
        let obs = assert_laws(&h);
        assert_eq!(event_names(&obs), "St0 Et0 St2 Et2");
    }
}

#[test]
fn a_shared_dependency_runs_once() {
    // t3 depends on t1 and t2, both depend on t0.
    let h = graph(
        &[
            (false, 0, NONE, NONE, NONE),
            (false, 20, &[0], NONE, NONE),
            (false, 0, &[0], NONE, NONE),
            (false, 0, &[1, 2], NONE, NONE),
        ],
        &[3],
        false,
    );
    assert_laws(&h);
}

#[test]
fn a_task_in_depends_and_depends_post_runs_before_and_after() {
    let h = graph(
        &[(false, 0, NONE, NONE, NONE), (false, 0, &[0], &[0], NONE)],
        &[1],
        false,
    );
    // "A task listed in both `depends` and `depends_post` runs twice"
    let obs = assert_laws(&h);
    assert_eq!(event_names(&obs), "St0 Et0 St1 Et1 St0 Et0");
}

#[test]
fn wait_for_orders_but_does_not_add() {
    let waits = graph(
        &[(false, 50, NONE, NONE, NONE), (false, 0, NONE, NONE, &[0])],
        &[1],
        false,
    );
    assert_laws(&waits);
    let both = graph(
        &[(false, 50, NONE, NONE, NONE), (false, 0, NONE, NONE, &[0])],
        &[1, 0],
        false,
    );
    assert_laws(&both);
}

#[test]
fn a_failed_dependency_skips_the_task_and_its_cleanup() {
    // t2 depends on t0, which fails; t1 is t2's cleanup.
    let h = graph(
        &[
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, NONE, NONE),
            (false, 0, &[0], &[1], NONE),
        ],
        &[2],
        false,
    );
    assert_laws(&h);
}

#[test]
fn a_cleanup_task_whose_dependency_failed_does_not_start() {
    // t0 passes; its cleanup t1 depends on t2, which fails; its cleanup t3 does not.
    let h = graph(
        &[
            (false, 0, NONE, &[1, 3], NONE),
            (false, 0, &[2], NONE, NONE),
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, NONE, NONE),
        ],
        &[0],
        false,
    );
    assert_laws(&h);
}

#[test]
fn a_failure_does_not_stop_owed_cleanup() {
    // t3, a long task beside the others, logs its end only when mise's
    // failure kill reaches it; it starts logging after its trap is set. t1
    // passes once t3 has started, its cleanup t2 starts, then t0 fails. t2
    // ends only after t3's end, so t2 ran through the kill and was spared.
    let mut h = graph(
        &[
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, &[2], NONE),
            (false, 0, NONE, NONE, NONE),
            (false, 20_000, NONE, NONE, NONE),
        ],
        &[0, 1, 3],
        false,
    );
    h.tasks[0].end_after = Some((Mark::Start, 2));
    h.tasks[1].end_after = Some((Mark::Start, 3));
    h.tasks[2].end_after = Some((Mark::End, 3));
    h.tasks[3].logs_end_on_term = true;
    for _ in 0..3 {
        let began = Instant::now();
        let obs = assert_laws(&h);
        let order = [
            first(&obs, Mark::Start, 2),
            first(&obs, Mark::End, 0),
            first(&obs, Mark::End, 3),
            first(&obs, Mark::End, 2),
        ];
        assert!(
            order.iter().all(Option::is_some) && order.is_sorted(),
            "t2 did not run through the failure kill and finish: {}",
            event_names(&obs)
        );
        assert!(
            began.elapsed() < Duration::from_secs(15),
            "the failure kill never reached t3: {}",
            event_names(&obs)
        );
    }
}

// ---------------------------------------------------------------------------
// Calibration: wrong runs the check must reject, one per law.
// ---------------------------------------------------------------------------

fn events(spec: &str) -> Vec<(Mark, usize)> {
    spec.split_whitespace()
        .map(|e| {
            (
                if e.starts_with('S') {
                    Mark::Start
                } else {
                    Mark::End
                },
                e[2..].parse().unwrap(),
            )
        })
        .collect()
}

fn rejected_by(h: &History, spec: &str, success: bool) -> &'static str {
    let obs = Observation {
        events: events(spec),
        success,
    };
    check(h, &obs)
        .expect_err("the check accepted a wrong run")
        .law
}

#[test]
fn calibration_rejects_a_wrong_run_for_each_law() {
    let chain = graph(
        &[(false, 0, NONE, NONE, NONE), (false, 0, &[0], NONE, NONE)],
        &[1],
        false,
    );
    assert_eq!(
        check(
            &chain,
            &Observation {
                events: events("St0 Et0 St1 Et1"),
                success: true
            }
        )
        .err()
        .map(|v| v.law),
        None
    );
    assert_eq!(rejected_by(&chain, "St0 Et0 St0 Et0 St1 Et1", true), LAW1); // a shared dependency ran twice
    assert_eq!(rejected_by(&chain, "St1 Et1", true), LAW1); // a needed task never ran
    assert_eq!(rejected_by(&chain, "St0 Et0 St1 Et1", false), LAW1); // nothing failed, exit non-zero
    assert_eq!(rejected_by(&chain, "St0 St1 Et0 Et1", true), LAW2); // started before its dependency ended

    let waits = graph(
        &[(false, 0, NONE, NONE, NONE), (false, 0, NONE, NONE, &[0])],
        &[1],
        false,
    );
    assert_eq!(rejected_by(&waits, "St0 Et0 St1 Et1", true), LAW1); // wait_for added a task
    let both = graph(
        &[(false, 0, NONE, NONE, NONE), (false, 0, NONE, NONE, &[0])],
        &[1, 0],
        false,
    );
    assert_eq!(rejected_by(&both, "St1 Et1 St0 Et0", true), LAW3); // did not wait

    let post = graph(
        &[(false, 0, NONE, NONE, NONE), (false, 0, NONE, &[0], NONE)],
        &[1],
        false,
    );
    assert_eq!(rejected_by(&post, "St1 St0 Et0 Et1", true), LAW4); // cleanup started before its owner ended
    assert_eq!(rejected_by(&post, "St1 St0 Et0 Et1 St0 Et0", true), LAW4); // an early run, then a proper one
    let post_and_failure = graph(
        &[
            (false, 0, NONE, NONE, NONE),
            (false, 0, NONE, &[0], NONE),
            (true, 0, NONE, NONE, NONE),
        ],
        &[1, 2],
        false,
    );
    assert_eq!(
        rejected_by(&post_and_failure, "St1 St0 Et0 St2 Et2", false),
        LAW4
    ); // cleanup of an owner with no end, before anything failed
    assert!(
        check(
            &post,
            &Observation {
                events: events("St1 Et1 St0 Et0"),
                success: true
            }
        )
        .is_ok()
    );

    let failing = failing_owner_with_a_cleanup_chain();
    assert_eq!(
        rejected_by(&failing, "St0 Et0 St1 Et1 St2 Et2", false),
        LAW5
    ); // the third link was dropped
    assert_eq!(
        rejected_by(&failing, "St0 Et0 St1 Et1 St2 Et2 St3", false),
        LAW5
    ); // the stop killed owed cleanup
    assert_eq!(
        rejected_by(&failing, "St0 Et0 St1 Et1 St2 Et2 St3 Et3", true),
        LAW5
    ); // a failure exited 0
    let skipped = graph(
        &[(true, 0, NONE, NONE, NONE), (false, 0, &[0], NONE, NONE)],
        &[1],
        false,
    );
    assert_eq!(rejected_by(&skipped, "St0 Et0 St1 Et1", false), LAW2); // started although its dependency failed
    let orphan = graph(
        &[
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, NONE, NONE),
            (false, 0, &[0], &[1], NONE),
        ],
        &[2],
        false,
    );
    assert_eq!(rejected_by(&orphan, "St0 Et0 St1 Et1", false), LAW4); // cleanup ran, but its owner never started
}

#[test]
fn calibration_accepts_an_unlogged_owner_only_when_the_stop_can_have_killed_it() {
    let accepts = |h: &History, spec: &str| {
        let events = events(spec);
        let success = false;
        check(h, &Observation { events, success }).unwrap_or_else(|v| panic!("{v:?}"));
    };

    // A run that failed on CI: t1 failed as t2 started, and the stop killed t2
    // before it logged that. t6 is t2's cleanup.
    let ci = graph(
        &[
            (false, 12, NONE, NONE, NONE),
            (true, 23, NONE, &[4], NONE),
            (false, 31, &[0], &[6], NONE),
            (true, 8, &[2], NONE, &[1]),
            (false, 0, &[0], NONE, NONE),
            (false, 14, &[1, 3, 4], NONE, NONE),
            (false, 39, NONE, NONE, &[5]),
        ],
        &[5],
        false,
    );
    accepts(&ci, "St1 St0 Et0 Et1 St0 St6 Et0 St4 Et4 Et6");
    // t6 started before anything failed.
    assert_eq!(
        rejected_by(&ci, "St1 St0 Et0 St6 Et1 St0 Et0 St4 Et4 Et6", false),
        LAW4
    );
    // t2 was not ready: its dependency t0 had not ended.
    assert_eq!(
        rejected_by(&ci, "St1 St0 Et1 St6 Et0 St0 Et0 St4 Et4 Et6", false),
        LAW4
    );
    // t2 had no job to start in beside t1.
    let mut one_job = ci.clone();
    one_job.jobs = 1;
    assert_eq!(
        rejected_by(&one_job, "St0 Et0 St1 Et1 St6 Et6 St0 Et0 St4 Et4", false),
        LAW4
    );

    // t2 is t1's cleanup, and t1 waits for t3.
    let mut waits = graph(
        &[
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, &[2], &[3]),
            (false, 0, NONE, NONE, NONE),
            (false, 0, NONE, NONE, NONE),
        ],
        &[0, 1, 3],
        false,
    );
    accepts(&waits, "St0 St3 Et3 Et0 St2 Et2");
    // t1 still waited for t3.
    assert_eq!(rejected_by(&waits, "St0 St3 Et0 St2 Et2", false), LAW4);
    // t2 ran before t1, its only run, which the log does show.
    assert_eq!(
        rejected_by(&waits, "St0 St3 Et3 Et0 St2 Et2 St1", false),
        LAW4
    );
    // Nothing stops this run, so nothing kills t1.
    waits.continue_on_error = true;
    assert_eq!(
        rejected_by(&waits, "St0 St3 Et3 Et0 St2 Et2", false),
        LAW1 // t1 is needed but never ran
    );

    // t1 waits for t0, whose failure stops the run before t1 can start.
    let after_failure = graph(
        &[
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, &[2], &[0]),
            (false, 0, NONE, NONE, NONE),
        ],
        &[0, 1],
        false,
    );
    assert_eq!(rejected_by(&after_failure, "St0 Et0 St2 Et2", false), LAW4);

    // t1 is named, and is also t3's cleanup. The log shows that run of t1, and
    // its cleanup t2 started before it ended.
    let both_ways = graph(
        &[
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, &[2], NONE),
            (false, 0, NONE, NONE, NONE),
            (false, 0, NONE, &[1], NONE),
        ],
        &[0, 1, 3],
        false,
    );
    accepts(&both_ways, "St0 St3 Et3 Et0 St1 Et1 St2 Et2");
    assert_eq!(
        rejected_by(&both_ways, "St0 Et0 St1 St2 Et1 St2 Et2", false),
        LAW4
    );

    // t2 depends on t0, which is also the cleanup of t1; t3 is t2's cleanup.
    let dependency_is_cleanup = graph(
        &[
            (false, 0, NONE, NONE, NONE),
            (true, 0, NONE, &[0], NONE),
            (false, 0, &[0], &[3], NONE),
            (false, 0, NONE, NONE, NONE),
        ],
        &[1, 2],
        false,
    );
    accepts(&dependency_is_cleanup, "St0 St1 Et0 Et1 St3 Et3 St0 Et0");
    // t0 passed after t1 ended, but before mise noticed.
    accepts(&dependency_is_cleanup, "St0 St1 Et1 Et0 St3 Et3 St0 Et0");
    // The only end of t0 is that of t1's cleanup: the stop killed the run t2
    // needs, after or before it logged its start.
    for killed in ["St0 St1 Et1 St0 Et0 St3 Et3", "St1 Et1 St0 Et0 St3 Et3"] {
        assert_eq!(rejected_by(&dependency_is_cleanup, killed, false), LAW4);
    }

    // The first run of t0 can be the one t2 needs, if mise noticed the failure
    // only after it passed; the second is then t1's cleanup.
    accepts(&dependency_is_cleanup, "St1 Et1 St0 Et0 St0 St3 Et3 Et0");
    // t1's cleanup started after the stop, so no run of t0 passed before the stop.
    assert_eq!(
        rejected_by(
            &dependency_is_cleanup,
            "St1 Et1 St0 St0 Et0 St3 Et3 Et0",
            false
        ),
        LAW4
    );

    // t1 and t2 own a cleanup task each, t3 and t4, so with t0, which fails, they
    // need three jobs at the stop.
    let mut two_owners = graph(
        &[
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, &[3], NONE),
            (false, 0, NONE, &[4], NONE),
            (false, 0, NONE, NONE, NONE),
            (false, 0, NONE, NONE, NONE),
        ],
        &[0, 1, 2],
        false,
    );
    two_owners.jobs = 2;
    assert_eq!(
        rejected_by(&two_owners, "St0 Et0 St3 Et3 St4 Et4", false),
        LAW4
    );
    two_owners.jobs = 3;
    accepts(&two_owners, "St0 Et0 St3 Et3 St4 Et4");
    // One owner of both needs only two.
    two_owners.jobs = 2;
    two_owners.tasks[1].depends_post = vec![3, 4];
    accepts(&two_owners, "St0 Et0 St3 Et3 St4 Et4");

    // t3 becomes ready when t0 ends, but then t1, which fails, and t2 hold two
    // jobs until the stop. t4 is t3's cleanup.
    let mut busy = graph(
        &[
            (false, 0, NONE, NONE, NONE),
            (true, 0, NONE, NONE, NONE),
            (false, 0, NONE, NONE, NONE),
            (false, 0, &[0], &[4], NONE),
            (false, 0, NONE, NONE, NONE),
            (false, 0, &[2, 3], NONE, NONE),
        ],
        &[1, 5],
        false,
    );
    busy.jobs = 2;
    assert_eq!(
        rejected_by(&busy, "St0 St1 Et0 St2 Et1 St4 Et4", false),
        LAW4
    );
    // t2 ended before mise noticed the failure, so t3 can have had its job.
    accepts(&busy, "St0 St1 Et0 St2 Et1 Et2 St4 Et4");
    busy.jobs = 3;
    accepts(&busy, "St0 St1 Et0 St2 Et1 St4 Et4");

    // t1 is t0's cleanup, which the stop does not kill, so it logs its start.
    let chain = failing_owner_with_a_cleanup_chain();
    assert_eq!(rejected_by(&chain, "St0 Et0 St2 Et2 St3 Et3", false), LAW4);
}
