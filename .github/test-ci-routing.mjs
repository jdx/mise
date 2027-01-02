// Run with node --test .github/test-ci-routing.mjs after aube install.
// These admission expressions use the subset shared by Actions and JavaScript.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  chmodSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { runInNewContext } from "node:vm";
import { parse } from "yaml";

function jobs(name) {
  return parse(
    readFileSync(new URL(`./workflows/${name}.yml`, import.meta.url), "utf8"),
  ).jobs;
}
function matches(expression, github, context = {}) {
  return runInNewContext(`(${expression.replace(/^\$\{\{|\}\}$/g, "")})`, {
    github,
    ...context,
    startsWith: (value, prefix) => value.startsWith(prefix),
    contains: (values, value) => values.includes(value),
    fromJSON: JSON.parse,
  });
}
const bot = "jdx-octroi[bot]";
function pr(
  login,
  {
    actor = login,
    rerun = actor,
    repo = "jdx/mise",
    branch = "mise/upgrade-tools",
    id = login === bot ? 375777018 : 1,
  } = {},
) {
  return {
    event_name: "pull_request",
    repository: "jdx/mise",
    actor,
    triggering_actor: rerun,
    head_ref: branch,
    event: {
      pull_request: {
        user: { login, id },
        head: { repo: { full_name: repo } },
      },
    },
  };
}

for (const [label, github, expected] of [
  ["owner", pr("jdx"), "maintainer"],
  ["maintainer", pr("mise-en-dev"), "maintainer"],
  ["upgrade", pr(bot), "hosted"],
  ["upgrade rerun", pr(bot, { rerun: "jdx" }), "hosted"],
  ["fork", pr("jdx", { repo: "fork/mise" }), null],
  ["outside author", pr("other", { actor: "jdx" }), null],
  ["outside actor", pr("jdx", { actor: "other" }), null],
  ["outside rerun", pr(bot, { rerun: "other" }), null],
  ["wrong branch", pr(bot, { branch: "release/v1" }), null],
  ["wrong app", pr(bot, { id: 2 }), null],
  ["main", { event_name: "push", actor: "jdx" }, "maintainer"],
  [
    "automation push",
    { event_name: "push", actor: "github-actions[bot]" },
    "hosted",
  ],
]) {
  test(label, () => {
    for (const name of ["test", "registry", "docs", "test-vfox"]) {
      const workflow = jobs(name);
      for (const route of ["maintainer", "hosted"]) {
        assert.equal(
          matches(workflow[route].if, github),
          expected === route,
          name + " " + route,
        );
        assert.equal(workflow[route].with["runner-policy"], route);
      }
      assert.equal(workflow.hosted.secrets, undefined);
    }
    for (const job of [jobs("release").gate, jobs("docs-showreel").showreel]) {
      assert.equal(
        matches(job.steps[0].if, github),
        expected === null,
        job.name,
      );
      assert.equal(job.steps[0].run, "exit 1");
    }
  });
}

// Runs the shell of a step as Actions does and returns its outputs. `gh` is the
// shell that stands in for the GitHub CLI.
function outputs(step, env, gh = "exit 1") {
  const dir = mkdtempSync(join(tmpdir(), "mise-ci-"));
  try {
    writeFileSync(join(dir, "gh"), `#!/usr/bin/env bash\n${gh}\n`);
    chmodSync(join(dir, "gh"), 0o755);
    const file = join(dir, "output");
    writeFileSync(file, "");
    execFileSync("bash", ["-e", "-c", step.run], {
      env: {
        PATH: `${dir}:${process.env.PATH}`,
        GITHUB_OUTPUT: file,
        GITHUB_STEP_SUMMARY: join(dir, "summary"),
        ...env,
      },
      stdio: "ignore",
    });
    return Object.fromEntries(
      readFileSync(file, "utf8")
        .split("\n")
        .filter(Boolean)
        .map((line) => line.split("=")),
    );
  } finally {
    rmSync(dir, { recursive: true });
  }
}

// test-ci and registry-ci have to pass before a release is published, and both
// come from its pull request alone.
test("a release commit is tested once", () => {
  const release = pr("mise-en-dev", { branch: "release/2027.1.1" });
  const push = { event_name: "push", actor: "mise-en-dev" };
  const on = (name) =>
    parse(
      readFileSync(new URL(`./workflows/${name}.yml`, import.meta.url), "utf8"),
    ).on;

  for (const name of ["test", "registry"]) {
    const { push: pushes, pull_request: pulls } = on(name);
    assert.equal(pushes?.tags, undefined, name);
    // Without `branches`, a push trigger would match every branch.
    assert.ok(
      pushes === undefined ||
        pushes.branches.every((branch) => /^[a-z]+$/.test(branch)),
      name,
    );
    assert.ok(pulls.branches.includes("main"), name);
    assert.equal(pulls.paths, undefined, name);
    assert.ok(matches(jobs(name).maintainer.if, release), name);
  }

  // The path filter can leave the pull request out, so the push has this one.
  assert.deepEqual(on("test-vfox").push.branches, ["release/**"]);
  const vfox = jobs("test-vfox");
  assert.ok(matches(vfox.maintainer.if, push));
  assert.ok(!matches(vfox.maintainer.if, release));
  assert.ok(!matches(vfox.hosted.if, release));
});

test("a release pull request tests everything, whatever it changes", () => {
  const env = {
    GITHUB_EVENT_NAME: "pull_request",
    GITHUB_HEAD_REF: "release/2027.1.1",
    CHECK_RUNNER: "",
    CHECK_JOB: "",
  };
  const classify = jobs("test-impl")["classify-changes"].steps.find(
    (step) => step.id === "classify",
  );
  assert.deepEqual(outputs(classify, env), { "full-ci": "true" });

  const registry = jobs("registry-impl");
  const check = registry["check-changes"].steps.find(
    (step) => step.id === "check",
  );
  assert.deepEqual(outputs(check, env), { "registry-changed": "true" });
  // With a list of changed tools, test-tool would leave the other ones out.
  const list = registry["list-changed-tools"].if.replace(
    "needs.check-changes.outputs.registry-changed",
    "'true'",
  );
  assert.ok(!matches(list, pr("mise-en-dev", { branch: "release/2027.1.1" })));
  assert.ok(matches(list, pr("jdx", { branch: "registry/add-tool" })));
});

const impl = jobs("test-impl");
const mainPush = { event_name: "push", ref: "refs/heads/main", sha: "abc" };

test("only pushes to main look for results to reuse", () => {
  const steps = impl["classify-changes"].steps;
  const reuse = steps.find((step) => step.id === "reuse");
  assert.equal(reuse["continue-on-error"], true);
  // The check that main requires and that start-release.yml looks for.
  assert.equal(reuse.with.jobs, "test-ci");
  for (const [github, vars, expected] of [
    [mainPush, {}, true],
    [mainPush, { REUSE_PR_TESTS: "false" }, false],
    [{ ...mainPush, ref: "refs/heads/mise" }, {}, false],
    [{ ...mainPush, event_name: "schedule" }, {}, false],
    [{ ...mainPush, event_name: "workflow_dispatch" }, {}, false],
    [{ ...pr("jdx"), ref: "refs/pull/1/merge" }, {}, false],
  ]) {
    assert.equal(matches(reuse.if, github, { vars }), expected);
  }

  for (const [name, job] of [
    ["test", "maintainer"],
    ["test", "hosted"],
    ["windows-cache", "test"],
    ["runner-check", "check"],
  ]) {
    // GitHub starts no run if a called job asks for more than its caller has.
    for (const [scope, access] of Object.entries(
      impl["classify-changes"].permissions,
    )) {
      assert.equal(jobs(name)[job].permissions[scope], access, name);
    }
  }
});

test("a push that reuses results never replaces one that waits", () => {
  const { concurrency } = parse(
    readFileSync(new URL("./workflows/test.yml", import.meta.url), "utf8"),
  );
  const group = concurrency.group.slice(concurrency.group.lastIndexOf("${{"));
  const groupOf = (github, vars = {}) => matches(group, github, { vars });
  assert.equal(groupOf(mainPush), "abc");
  assert.equal(groupOf(mainPush, { REUSE_PR_TESTS: "false" }), mainPush.ref);
  const pull = { ...pr("jdx"), ref: "refs/pull/1/merge", sha: "abc" };
  assert.equal(groupOf(pull), pull.ref);
});

test("reused results leave only the Linux jobs that are still needed", () => {
  const classify = impl["classify-changes"].steps.find(
    (step) => step.id === "classify",
  );
  const env = {
    GITHUB_EVENT_NAME: "push",
    GITHUB_REPOSITORY: "jdx/mise",
    GITHUB_SHA: "abc",
    BEFORE_SHA: "def",
    REUSED_RUN: "7",
  };
  const many = Array.from({ length: 300 }, (_, i) => `src/${i}.rs`);
  for (const [paths, reused] of [
    [["src/main.rs"], "all"],
    [["src/main.rs", "docs/index.md", "README.md"], "all"],
    [["docs/index.md", "README.md"], "except-linux"],
    [["src/main.rs", "Cargo.lock"], "except-linux"],
    [["src/main.rs", "crates/vfox/Cargo.toml"], "except-linux"],
    [["src/main.rs", "mise.lock"], "except-linux"],
    [[], "except-linux"],
    [many, "except-linux"],
  ]) {
    assert.deepEqual(
      outputs(classify, env, `printf '%s' '${paths.join("\n")}'`),
      { reused, "full-ci": "false" },
      paths.slice(0, 3).join(),
    );
  }
  assert.deepEqual(outputs(classify, env, "echo src/main.rs; exit 1"), {
    reused: "except-linux",
    "full-ci": "false",
  });
  assert.deepEqual(outputs(classify, { ...env, REUSED_RUN: "" }), {
    "full-ci": "true",
  });
});

test("test-ci accepts skipped jobs only for docs and reused results", () => {
  const gate = impl["test-ci"];
  const check = gate.steps.find((step) => step.name === "Check CI job results");
  const linux = ["build-ubuntu", "lint"];
  const rest = gate.needs.filter(
    (job) => job !== "classify-changes" && !linux.includes(job),
  );
  const passes = (fullCi, reused, succeeded, event = mainPush) => {
    const run = check.run.replace(/\$\{\{ (.*?) \}\}/g, (_, key) => {
      if (key === "github.event_name") return event.event_name;
      if (key.endsWith(".outputs.full-ci")) return fullCi;
      const job = key.match(/^needs\.(.*)\.result$/)[1];
      return job === "classify-changes" || succeeded.includes(job)
        ? "success"
        : "skipped";
    });
    try {
      outputs(
        { run },
        {
          GITHUB_EVENT_NAME: event.event_name,
          GITHUB_REF: event.ref,
          REUSED: reused,
        },
      );
      return true;
    } catch {
      return false;
    }
  };
  const all = [...linux, ...rest];
  const pull = { event_name: "pull_request", ref: "refs/pull/1/merge" };

  assert.ok(passes("true", "", all));
  for (const job of all) {
    const others = all.filter((other) => other !== job);
    assert.ok(!passes("true", "", others), job);
  }
  assert.ok(passes("false", "", linux, pull));
  assert.ok(!passes("false", "", [], pull));

  assert.ok(passes("false", "all", []));
  assert.ok(passes("false", "except-linux", [...linux, "unit-linux"]));
  assert.ok(!passes("false", "except-linux", linux));
  assert.ok(!passes("false", "except-linux", []));
  assert.ok(!passes("true", "all", []));
  assert.ok(!passes("false", "other", []));
  for (const event of [pull, { ...mainPush, event_name: "schedule" }]) {
    assert.ok(!passes("false", "all", [], event));
  }
});

test("shared Linux steps use the selected cache backend", () => {
  const cache = jobs("build-ubuntu").hosted.steps.find((step) =>
    step.uses?.startsWith("jdx/mr-boxington-action@"),
  );
  for (const [policy, backend] of [
    ["hosted", "github"],
    ["maintainer", "local"],
  ]) {
    const expression = cache.with.backend.replace(
      "inputs.runner-policy",
      JSON.stringify(policy),
    );
    assert.equal(matches(expression, {}), backend);
  }
});
