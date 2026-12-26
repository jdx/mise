// Runs on hosted CI runners. Extract the exact ZIP the reader downloads.
import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { unzipSync } from "fflate";
import { starters } from "./starters.data.ts";
import { projectConfig, runtimes } from "../components/setup-plan.ts";
import { archive } from "./project-archive.ts";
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
  return (dir: string, ...args: string[]) =>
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
