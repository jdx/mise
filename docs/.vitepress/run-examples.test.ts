// Runs on hosted CI runners. Extract the exact ZIP the reader downloads.
import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  mkdtempSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
  rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { unzipSync } from "fflate";
import { starters } from "./starters.data.ts";
import { projectConfig, runtimes } from "../components/setup-plan.ts";
import { archive, namedFiles } from "./project-archive.ts";
import { chapters } from "./course.data.ts";

function extract(t: TestContext, zip: string) {
  const root = mkdtempSync(join(tmpdir(), "mise examples "));
  t.after(() => rmSync(root, { recursive: true, force: true, maxRetries: 3 }));
  for (const [name, body] of Object.entries(
    unzipSync(Buffer.from(zip.split(",")[1], "base64")),
  )) {
    const target = join(root, name);
    mkdirSync(dirname(target), { recursive: true });
    writeFileSync(target, body);
  }
  const run = (dir: string, ...args: string[]) =>
    execFileSync("mise", args, {
      cwd: join(root, dir),
      encoding: "utf8",
      env: {
        ...process.env,
        NODE_TEST_CONTEXT: undefined,
        MISE_TRUSTED_CONFIG_PATHS: root,
        MISE_GLOBAL_CONFIG_FILE: join(root, "global.toml"),
        MISE_YES: "1",
      },
    }).trim();
  return Object.assign(run, { root });
}
for (const [name, { zip }] of Object.entries(starters())) {
  test("check the " + name + " starter", (t) => {
    const mise = extract(t, zip);
    mise(".", "install");
    mise(".", "run", "check");
    if (name === "monorepo") mise(".", "run", "//api:test");
  });
}
test("Hello from a chapter download", (t) => {
  const mise = extract(t, chapters().at(-1)!.zip);
  mise("hello", "install");
  mise("hello", "run", "check");
  assert.match(mise("hello", "run", "hello"), /Hello, Ada!/);
  assert.match(mise("hello", "run", "//site:preview"), /Site on v24\./);
});

test("Hello in a clean checkout", (t) => {
  const { files } = chapters().find(({ page }) => page === "learn/team.md")!;
  const shared = { ...files };
  delete shared["mise.local.toml"];
  const mise = extract(t, archive(shared));
  mise(".", "install");
  mise(".", "run", "check");
  assert.match(mise(".", "run", "hello"), /Hello, world!/);
});

test("the web app and API share a generated module", (t) => {
  const source = readFileSync(
    new URL("../tasks/web-api.md", import.meta.url),
    "utf8",
  );
  const files = namedFiles(source);
  const mise = extract(t, archive(files));
  mise(".", "install");
  for (const status of ["passed", "skipped"]) {
    mise(".", "run", "--report-file", "report.json", "check");
    const report = JSON.parse(
      readFileSync(join(mise.root, "report.json"), "utf8"),
    );
    const builds = report.tasks.filter(
      (task: { name: string }) => task.name === "build",
    );
    assert.equal(builds.length, 1);
    assert.equal(builds[0].status, status);
  }
});

test("run all versions from the setup planner", (t) => {
  const mise = extract(
    t,
    archive({
      "mise.toml": projectConfig(runtimes.map((runtime) => runtime.tool)),
    }),
  );
  mise(".", "install");
  const output = mise(".", "run", "versions");
  for (const pattern of [
    /v24\./,
    /Python 3\.14\./,
    /go1\.25\./,
    /rustc 1\.92\./,
  ])
    assert.match(output, pattern);
});
