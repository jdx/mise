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
      stdio: "pipe",
      env: {
        ...process.env,
        NODE_TEST_CONTEXT: undefined,
        MISE_TRUSTED_CONFIG_PATHS: root,
        // CI names a commit in the outer checkout, absent from these temporary repos.
        MISE_AFFECTED_HEAD: "HEAD",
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

function lesson(path: string) {
  const source = readFileSync(
    new URL(`../${path}.md`, import.meta.url),
    "utf8",
  );
  const fragments = Array.from(
    source.matchAll(/^```toml\r?\n([\s\S]*?)^```/gm),
    (m) => m[1],
  );
  return { files: namedFiles(source), fragments };
}

test("a clean checkout needs the local npm package", (t) => {
  const { files } = lesson("learn/first-failure");
  const mise = extract(t, archive(files));
  mise(".", "install");
  const npm = (...args: string[]) => mise(".", "exec", "--", "npm", ...args);
  npm("install", "--package-lock-only", "--offline", "--ignore-scripts");
  assert.throws(() => npm("test"), /ERR_MODULE_NOT_FOUND.*hello-local/);
  npm("ci", "--offline");
  assert.match(npm("test"), /Greeting passed/);
});

test("task overrides affect later expansions and the child environment", (t) => {
  const {
    files,
    fragments: [replacement, inspect],
  } = lesson("concepts/task-values");
  const mise = extract(t, archive(files));
  const config = join(mise.root, "mise.toml");
  assert.match(mise(".", "run", "show"), /headed --mode=headless/);
  const updated =
    files["mise.toml"].replace(/^run = .*$/m, replacement) + "\n" + inspect;
  writeFileSync(config, updated);
  mise(".", "install");
  assert.match(mise(".", "run", "show"), /headed --mode=headed/);
  assert.match(mise(".", "run", "inspect", "smoke"), /headless smoke/);
  writeFileSync(config, updated + 'env = { MODE = "{{ vars.mode }}" }\n');
  assert.match(mise(".", "run", "inspect", "smoke"), /headed smoke/);
});

function commitExample(root: string) {
  const git = (...args: string[]) => execFileSync("git", args, { cwd: root });
  git("init", "-b", "main");
  git("add", ".");
  git(
    "-c",
    "user.name=Demo",
    "-c",
    "user.email=demo@example.org",
    "-c",
    "commit.gpgSign=false",
    "commit",
    "-m",
    "baseline",
  );
}

test("the Renovate migration previews only the runtime group", (t) => {
  const {
    fragments: [policy],
  } = lesson("dev-tools/update-migration");
  const mise = extract(
    t,
    archive({
      "mise.toml": '[tools]\nnode = "24"\npython = "3.14"\n\n' + policy,
    }),
  );
  commitExample(mise.root);
  const preview = mise(
    ".",
    "upgrade",
    "--pr",
    "--dry-run",
    "--group",
    "runtime",
  );
  assert.match(preview, /mise\/upgrade-runtime/);
  assert.match(preview, /tool node/);
  const groups = JSON.parse(
    mise(".", "upgrade", "--pr", "--dry-run", "--json"),
  );
  assert.equal(groups.length, 1);
  assert.deepEqual(groups[0].tools, ["node"]);
});

test("a shared package change also selects its consumers", (t) => {
  const { files } = lesson("tasks/workspace-example");
  const mise = extract(t, archive(files));
  commitExample(mise.root);
  mise(".", "install", "--monorepo");
  const affected = () =>
    mise(".", "run", "--affected", "--affected-uncommitted", "test");
  const label = join(mise.root, "shared/label.txt");
  writeFileSync(label, "after\n");
  const all = affected();
  for (const name of ["api", "shared", "web"])
    assert.ok(all.includes(name), all);
  writeFileSync(label, files["shared/label.txt"]);
  writeFileSync(
    join(mise.root, "web/mise.toml"),
    files["web/mise.toml"].replace("echo web", "echo browser"),
  );
  const web = affected();
  assert.match(web, /browser/);
  assert.doesNotMatch(web, /api|shared/);
});

test("the web app and API share a generated module", (t) => {
  const { files } = lesson("tasks/web-api");
  const {
    fragments: [routes],
  } = lesson("learn/first-failure");
  files["mise.toml"] += "\n" + routes;
  const mise = extract(t, archive(files));
  mise(".", "install");
  assert.throws(
    () => mise(".", "doctor", "project"),
    (error: { stdout: string; stderr: string }) => {
      assert.match(error.stdout + error.stderr, /FAIL\s+routes/);
      return true;
    },
  );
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
    assert.match(mise(".", "doctor", "project"), /PASS\s+routes/);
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
