// Run with node --test .github/test-ci-routing.mjs after aube install.
// These admission expressions use the subset shared by Actions and JavaScript.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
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
