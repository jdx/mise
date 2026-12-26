import { tokens } from "./mise-toml/highlight.ts";
import { strFromU8, unzipSync } from "fflate";
import { namedFiles } from "./project-archive.ts";
import { projectConfig, runtimes } from "../components/setup-plan.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { contextualSidebars, navigation } from "./navigation.ts";
import { chapters } from "./course.data.ts";
import { sidebar } from "./sidebar.ts";
import {
  families,
  sectionFor,
  commandsFor,
} from "../components/related-commands.ts";
import {
  graph,
  preview,
  playgroundExamples,
  taskCommands,
} from "../components/project-preview.ts";

function page(path: string) {
  return readFileSync(new URL("../" + path + ".md", import.meta.url), "utf8");
}

test("every page has exactly one active destination and the matching sidebar", () => {
  const nav = navigation(sidebar);
  const menus = contextualSidebars(sidebar);
  for (const [file, groups] of Object.entries(menus)) {
    const path = file.replace(/(?:^|\/)index\.md$/, "/").replace(/\.md$/, "");
    const matches = nav.filter((item) =>
      new RegExp(item.activeMatch).test(path),
    );
    assert.deepEqual(
      matches.map((item) => item.text),
      [groups[0].text],
      path,
    );
  }
  assert.equal(menus["/dev-tools/backends/ubi.md"][0].text, "Reference");
  assert.equal(menus["/lang/python.md"][0].text, "Guides");
  assert.equal(menus["/cli/tasks/add.md"][0].text, "Reference");
  assert.equal(menus["/learn/index.md"][0].text, "Learn");
});

test("playground follows named edges, deduplicates shared dependencies and reports invalid graphs", () => {
  const { tasks, tools, variables } = preview(
    page("configuration/playground")
      .split("```toml editor share")[1]
      .split("```")[0],
  );
  assert.ok(tools.includes("node@24"));
  assert.ok(variables.includes("NODE_ENV=development"));
  assert.deepEqual(graph(tasks, "build").levels, [
    ["install", "syntax"],
    ["build"],
  ]);
  tasks.set("syntax", { depends: ["syntax", "install", "install"] });
  assert.deepEqual(graph(tasks, "syntax").edges.get("syntax"), ["install"]);
  assert.deepEqual(graph(tasks, "build").levels, [
    ["install"],
    ["syntax"],
    ["build"],
  ]);
  tasks.set("install", { depends: ["build"] });
  assert.throws(() => graph(tasks, "build"), /cycle/);
  tasks.delete("install");
  assert.throws(() => graph(tasks, "build"), /No local task/);
  assert.throws(() => preview("[tools"));
});

test("Hello program and tests work with shared and local names", (t) => {
  const cwd = mkdtempSync(join(tmpdir(), "mise-hello-"));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const course = chapters();
  const files = course.find(
    (chapter) => chapter.page === "learn/tasks.md",
  )!.files;
  for (const name of ["hello.mjs", "main.mjs", "hello.test.mjs"]) {
    writeFileSync(join(cwd, name), files[name]);
  }
  assert.ok(course.at(-1)!.files["site/mise.toml"]);
  assert.ok(course.at(-1)!.files[".github/workflows/check.yml"]);
  assert.equal(course.at(-1)!.files[".gitignore"], "mise.local.toml\n");
  assert.deepEqual(graph(preview(files["mise.toml"]).tasks, "check").levels, [
    ["syntax", "test"],
    ["check"],
  ]);
  for (const name of ["world", "Ada"]) {
    const result = execFileSync(process.execPath, ["main.mjs"], {
      cwd,
      env: { GUEST: name },
      encoding: "utf8",
    });
    assert.equal(result.trim(), "Hello, " + name + "!");
  }
  execFileSync(process.execPath, ["--test", "hello.test.mjs"], {
    cwd,
    env: {},
  });
});

test(
  "cookbook recipes parse and the local token check fails closed",
  { skip: process.platform === "win32" },
  (t) => {
    const cwd = mkdtempSync(join(tmpdir(), "mise-recipe-"));
    t.after(() => rmSync(cwd, { recursive: true, force: true }));
    const configs = ["workflows", "team", "services"].flatMap((name) =>
      Array.from(
        page("mise-cookbook/" + name).matchAll(/```toml\n([\s\S]+?)```/g),
        (match) => preview(match[1]),
      ),
    );
    const tasks = configs.find((config) =>
      config.tasks.has("check-token"),
    )!.tasks;
    const { run } = tasks.get("check-token") as { run: string };
    const check = (env: Record<string, string>) =>
      execFileSync("sh", ["-c", run], { cwd, env, encoding: "utf8" }).trim();
    assert.throws(() => check({}));
    assert.equal(check({ APP_TOKEN: "example" }), "Token present");
  },
);

test("related commands and project sections exist", () => {
  const schema = JSON.parse(
    readFileSync(new URL("../../schema/mise.json", import.meta.url), "utf8"),
  );
  const sections = families.flatMap(([keys]) => keys);
  assert.deepEqual(sections.sort(), Object.keys(schema.properties).sort());
  for (const [, names] of families)
    for (const name of names) assert.ok(page("cli/" + name));
  assert.equal(sectionFor("cli/tasks/add.md"), "tasks");
  assert.ok(commandsFor("tasks.build.run").includes("run"));
});

test("course ZIPs keep the project tree separate from machine setup", () => {
  for (const chapter of chapters()) {
    const files = unzipSync(Buffer.from(chapter.zip.split(",")[1], "base64"));
    assert.ok(files["README.md"]);
    for (const [path, body] of Object.entries(chapter.files)) {
      assert.equal(strFromU8(files["hello/" + path]), body);
    }
    assert.equal(
      "machine/mise.toml" in files,
      chapter.page === "learn/machine.md",
    );
    assert.ok(!("hello/mise.lock" in files));
  }
  assert.throws(() => namedFiles("```js [../app.js]\nunsafe\n```"));
});

test("all language combinations work in the playground", () => {
  assert.equal(projectConfig([]), "");
  for (let mask = 1; mask < 2 ** runtimes.length; mask++) {
    const tools = runtimes.filter((_, i) => mask & (1 << i));
    const config = projectConfig(tools.map((r) => r.tool));
    const result = preview(config);
    assert.deepEqual(
      result.tools,
      tools.map((r) => r.tool + "@" + r.version),
    );
    assert.ok(result.tasks.has("versions"));
    for (const runtime of runtimes)
      assert.equal(config.includes(runtime.check), tools.includes(runtime));
  }
});

test("static TOML preserves the downloaded file and highlights multiline values", () => {
  const source = projectConfig(["node", "go", "rust"]);
  const parts = tokens(source);
  assert.equal(parts.map((p) => p.text).join(""), source);
  assert.deepEqual(
    parts.filter((p) => p.kind === "heading").map((p) => p.text),
    ["[tools]", "[tasks.versions]"],
  );
  assert.deepEqual(
    parts.filter((p) => p.kind === "propertyName").map((p) => p.text),
    ["node", "go", "rust", "run"],
  );
  assert.equal(parts.filter((p) => p.kind === "string").length, 6);
  const nested = `  [[tools.node]]
options = { "quoted.key" = true, values = [42, "# value"] } # note
run = """
echo "<tag>"
"""
`;
  const result = tokens(nested);
  assert.equal(result.map((p) => p.text).join(""), nested);
  for (const [text, kind] of [
    ["[[tools.node]]", "heading"],
    ['"quoted.key"', "propertyName"],
    ["true", "bool"],
    ["42", "number"],
    ['"# value"', "string"],
    ["# note", "comment"],
    ['echo "<tag>"', "string"],
  ]) {
    assert.equal(result.find((p) => p.text === text)?.kind, kind, text);
  }
});

test("playground examples preview commands without executing them", () => {
  const python = preview(playgroundExamples["Python tests"]);
  assert.deepEqual(graph(python.tasks, "check").levels, [
    ["test", "syntax"],
    ["check"],
  ]);
  assert.deepEqual(taskCommands(python.tasks.get("test")).run, [
    "python -m unittest discover",
  ]);
  const tools = preview(playgroundExamples["Tool versions"]);
  assert.deepEqual(taskCommands(tools.tasks.get("versions")).run, [
    "node --version",
    "go version",
    "rustc --version",
  ]);
  assert.deepEqual(taskCommands("echo hello").run, ["echo hello"]);
  const shorthand = preview('[tasks]\ncheck = ["node --version", "npm test"]');
  assert.deepEqual(taskCommands(shorthand.tasks.get("check")).run, [
    "node --version",
    "npm test",
  ]);
  const parallel = { parallel: ["cargo test", "cargo doc"] };
  assert.deepEqual(taskCommands({ run: [parallel] }).run, [null]);
  assert.deepEqual(
    taskCommands({ run: ["echo start", parallel, "echo done"] }).run,
    ["echo start", null, "echo done"],
  );
  assert.deepEqual(taskCommands({ depends: ["test"] }).run, []);
  const dual = taskCommands({
    run: "build.sh",
    run_windows: ["build.cmd", parallel],
  });
  assert.deepEqual(dual.run, ["build.sh"]);
  assert.deepEqual(dual.windows, ["build.cmd", null]);
  assert.deepEqual(taskCommands({ run_windows: "test.cmd" }).windows, [
    "test.cmd",
  ]);
  assert.deepEqual(taskCommands({ run_windows: [] }).windows, []);
  assert.equal(taskCommands("test").windows, undefined);
  assert.equal(
    taskCommands({ file: "scripts/build.sh" }).file,
    "scripts/build.sh",
  );
  const broken = preview(playgroundExamples["Dependency cycle"]);
  assert.throws(() => graph(broken.tasks, "build"), /build → test → build/);
  assert.equal(preview(playgroundExamples["Blank file"]).tasks.size, 0);
});
