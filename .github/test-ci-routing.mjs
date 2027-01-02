// Run with node --test .github/test-ci-routing.mjs after aube install.
// These admission expressions use the subset shared by Actions and JavaScript.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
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
function matches(expression, github) {
  return runInNewContext(`(${expression.replace(/^\$\{\{|\}\}$/g, "")})`, {
    github,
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

// Runs the shell of a step as Actions does and returns its outputs.
function outputs(step, env) {
  const dir = mkdtempSync(join(tmpdir(), "mise-ci-"));
  try {
    const file = join(dir, "output");
    writeFileSync(file, "");
    execFileSync("bash", ["-e", "-c", step.run], {
      env: {
        PATH: process.env.PATH,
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
