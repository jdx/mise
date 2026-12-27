import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { miseEnv } from "./mise/environment.js";
import v1 from "./mise/opencode-v1.js";
import v2 from "./mise/opencode.js";

const root = new URL("../../", import.meta.url);
const read = (path) => readFileSync(new URL(path, root), "utf8");
const manifest = (path) => JSON.parse(read(path));

test("each marketplace installs the portable plugin with the current skill", () => {
  for (const dir of [".agents/plugins", ".github/plugin", ".cursor-plugin"]) {
    const { source } = manifest(dir + "/marketplace.json").plugins.find(
      (p) => p.name === "mise",
    );
    const path = source.path ?? source;
    assert.equal(manifest(path + "/plugin.json").name, "mise");
    const skill = read(path + "/skills/mise/SKILL.md");
    assert.ok(
      skill.includes(
        read("skills/mise/SKILL.md").match(/^description: .+$/m)[0],
      ),
    );
    assert.match(skill, /mise --cd \/ skills ls --json/);
  }
});

test("OpenCode and Pi use the command directory and leave the parent alone", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "mise agent "));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const sub = join(dir, "sub");
  mkdirSync(sub);
  mkdirSync(join(dir, "tool", "bin"), { recursive: true });
  writeFileSync(join(dir, "tool", "bin", "probe"), "#!/bin/sh\necho linked\n", {
    mode: 0o755,
  });
  writeFileSync(
    join(dir, "mise.toml"),
    '[env]\nAGENT_PROBE = "root"\n[tools]\n"http:probe" = "1.0.0"\n',
  );
  writeFileSync(join(sub, "mise.toml"), '[env]\nAGENT_PROBE = "sub"\n');
  const base = {
    HOME: dir,
    MISE_DATA_DIR: join(dir, "data"),
    MISE_CONFIG_DIR: join(dir, "config"),
    MISE_CACHE_DIR: join(dir, "cache"),
    MISE_STATE_DIR: join(dir, "state"),
    PATH: process.env.PATH,
    MISE_TRUSTED_CONFIG_PATHS: dir,
    MISE_OFFLINE: "1",
    MISE_CD: dir,
  };
  execFileSync("mise", ["link", "http:probe@1.0.0", join(dir, "tool")], {
    cwd: dir,
    env: base,
  });
  const old = await v1();
  let hook;
  const list = [];
  await v2.setup({
    shell: {
      hook(name, fn) {
        assert.equal(name, "create.before");
        hook = fn;
      },
    },
    skill: {
      transform(fn) {
        fn({ list: () => list, add: (skill) => list.push(skill) });
      },
    },
  });
  assert.equal(list[0].name, "mise");
  assert.match(list[0].content, /mise --cd \/ skills ls --json/);
  for (const [cwd, value] of [
    [dir, "root"],
    [sub, "sub"],
  ]) {
    const env = { ...base };
    await hook({ cwd, env });
    assert.equal(env.AGENT_PROBE, value);
    assert.equal(
      execFileSync("probe", [], { cwd, env, encoding: "utf8" }).trim(),
      "linked",
    );
    const output = { env: { ...base } };
    await old["shell.env"]({ cwd }, output);
    assert.equal(output.env.AGENT_PROBE, value);
    assert.equal((await miseEnv(cwd, base)).AGENT_PROBE, value);
  }
  assert.equal(base.AGENT_PROBE, undefined);
  assert.equal(
    (
      await miseEnv(dir, {
        ...base,
        CI: "true",
        GITHUB_ACTIONS: "true",
        MISE_YES: "1",
        MISE_TRUSTED_CONFIG_PATHS: "",
      })
    ).AGENT_PROBE,
    undefined,
  );
  assert.deepEqual(await miseEnv(dir, { PATH: dir }), {});
  writeFileSync(join(dir, "mise"), "#!/bin/sh\necho secret >&2\nexit 1\n", {
    mode: 0o755,
  });
  assert.deepEqual(await miseEnv(dir, { PATH: dir }), {});
});
