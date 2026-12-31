// Runs the mise.run Worker with a stand-in for its `fetch`, and the scripts it
// returns with a real `sh`.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("./mise-run.js", import.meta.url), "utf8");
const installer = `#!/bin/sh\nfor arg in "$@"; do printf '%s\\n' "$arg"; done\n`;

async function get(path, { headers = {}, upstream = 200 } = {}) {
  const fetched = [];
  let handler;
  vm.runInNewContext(source, {
    addEventListener: (_, listener) => (handler = listener),
    fetch: async (url) => {
      fetched.push(url);
      if (typeof upstream === "function") return upstream();
      return new Response(installer, { status: upstream });
    },
    Response,
    URL,
  });
  let response;
  handler({
    request: new Request(`https://mise.run${path}`, { headers }),
    respondWith: (value) => (response = value),
  });
  response = await response;
  return { status: response.status, body: await response.text(), fetched };
}

function sh(script, ...args) {
  return spawnSync("sh", ["-s", "--", ...args], {
    input: script,
    encoding: "utf8",
  });
}

const accepted = {
  "/gh/jdx/bootstrap": ["jdx/bootstrap"],
  "/gh/jdx/bootstrap/": ["jdx/bootstrap"],
  "/gh/jdx/bootstrap/mac": ["jdx/bootstrap", "-E", "mac"],
  "/gh/jdx/bootstrap@v1/mac-ci": ["jdx/bootstrap@v1", "-E", "mac-ci"],
  "/gh/a-b/.dotfiles@016ecdf": ["a-b/.dotfiles@016ecdf"],
};
for (const [path, args] of Object.entries(accepted)) {
  test(`${path} gives the installer its arguments`, async () => {
    const { status, body, fetched } = await get(path);
    assert.equal(status, 200);
    assert.deepEqual(fetched, ["https://mise.jdx.dev/install.sh"]);
    const expected = [
      "bootstrap",
      "--review",
      "--prompt-vars",
      "--from",
      ...args,
    ];
    assert.deepEqual(sh(body).stdout.trim().split("\n"), expected);
    // what the user adds comes last
    assert.deepEqual(sh(body, "--dry-run").stdout.trim().split("\n"), [
      ...expected,
      "--dry-run",
    ]);
  });
}

for (const path of [
  "/gh/",
  "/gh/jdx",
  "/gh/jdx/",
  "/gh//bootstrap",
  "/gh/jdx/bootstrap/mac/extra",
  "/gh/jdx/bootstrap@",
  "/gh/jdx/bootstrap@-f",
  "/gh/jdx/bootstrap/-y",
  "/gh/-jdx/bootstrap",
  "/gh/jdx/bootstrap@a@b",
  "/gh/jdx/boot'strap",
  "/gh/jdx/boot%27strap",
  "/gh/jdx/bootstrap/$(id)",
  "/gh/jdx/bootstrap/a%0Ab",
  "/gh/jdx/bootstrap/a;id",
  "/gh/jdx/bootstrap/`id`",
]) {
  test(`${path} is refused`, async () => {
    const { status, body, fetched } = await get(path);
    assert.equal(status, 404);
    assert.deepEqual(fetched, []);
    const result = sh(body);
    assert.equal(result.status, 1);
    assert.match(result.stderr, /^mise\.run: use https:/);
  });
}

const lost = () => Promise.reject(new Error("connection lost"));
const failures = {
  "an HTTP error": 500,
  "no connection": lost,
  "an interrupted download": () => ({ ok: true, status: 200, text: lost }),
};
for (const [name, upstream] of Object.entries(failures)) {
  test(`${name} is an error, not half a script`, async () => {
    const { status, body } = await get("/gh/jdx/bootstrap", { upstream });
    assert.equal(status, 502);
    const { status: exit, stderr } = sh(body);
    assert.equal(exit, 1);
    assert.match(stderr, /could not get the mise installer/);
  });
}

test("PowerShell is told that there is no installer for it", async () => {
  const headers = { "user-agent": "Mozilla/5.0 WindowsPowerShell/5.1" };
  assert.equal((await get("/gh/jdx/bootstrap", { headers })).status, 400);
});

test("the installer at / is unchanged", async () => {
  const { status, body } = await get("/");
  assert.equal(status, 200);
  assert.equal(body, installer);
});
