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
import { graph, preview } from "../components/project-preview.ts";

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
