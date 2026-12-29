import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  cpSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { setTimeout } from "node:timers/promises";
import { fileURLToPath, pathToFileURL } from "node:url";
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
    assert.equal((await miseEnv(cwd, base)).env.AGENT_PROBE, value);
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
    ).env.AGENT_PROBE,
    undefined,
  );
  assert.deepEqual((await miseEnv(dir, { PATH: dir })).env, {});
  writeFileSync(join(dir, "mise"), "#!/bin/sh\necho secret >&2\nexit 1\n", {
    mode: 0o755,
  });
  assert.deepEqual((await miseEnv(dir, { PATH: dir })).env, {});
});

const intro = "mise did not load this project's tools and environment: ";
const untrusted = /^mise did not load .* not trusted\. Ask the user .*\n$/;

// A project with its own home, and a base environment that trusts nothing.
function project(t) {
  const dir = mkdtempSync(join(tmpdir(), "mise agent "));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  mkdirSync(join(dir, "empty"));
  const env = { HOME: dir, PATH: process.env.PATH, MISE_OFFLINE: "1" };
  for (const name of ["DATA", "CONFIG", "CACHE", "STATE"]) {
    env[`MISE_${name}_DIR`] = join(dir, name.toLowerCase());
  }
  writeFileSync(join(dir, "mise.toml"), '[env]\nAGENT_PROBE = "s3cr3t"\n');
  return { dir, env, trusted: { ...env, MISE_TRUSTED_CONFIG_PATHS: dir } };
}

test("a failed lookup says why, without the values in mise's error", async (t) => {
  const { dir, env, trusted } = project(t);
  assert.match((await miseEnv(dir, env)).notice, untrusted);
  assert.equal((await miseEnv(dir, trusted)).notice, undefined);

  // mise quotes the template in its error.
  writeFileSync(
    join(dir, "mise.toml"),
    `[env]\nAGENT_PROBE = "{{ exec(command='echo s3cr3t; exit 3') }}"\n`,
  );
  const failed = await miseEnv(dir, trusted);
  assert.deepEqual(failed, {
    env: {},
    notice: intro + "`mise env` failed. Run `mise doctor` to see why.\n",
  });

  const empty = { PATH: join(dir, "empty") };
  assert.match(
    (await miseEnv(dir, empty)).notice,
    /could not be started\. Check .* PATH/,
  );
  // The command itself reports a directory that is gone.
  assert.deepEqual(await miseEnv(join(dir, "gone"), trusted), {
    env: {},
    notice: undefined,
  });

  const fake = (script) =>
    writeFileSync(join(dir, "empty", "mise"), `#!/bin/sh\n${script}\n`, {
      mode: 0o755,
    });
  fake(`echo "error: unexpected argument '--require-trust' found" >&2; exit 2`);
  assert.match((await miseEnv(dir, empty)).notice, /too old/);
  fake("echo s3cr3t");
  assert.equal((await miseEnv(dir, empty)).notice, failed.notice);
  const signal = AbortSignal.abort();
  await assert.rejects(miseEnv(dir, empty, signal), { name: "AbortError" });
});

test("OpenCode 1 adds the reason to the output of the first command", async (t) => {
  const { dir, env, trusted } = project(t);
  const plugin = await v1();
  let calls = 0;
  const run = async (sessionID, base) => {
    const callID = `call-${++calls}`;
    await plugin["shell.env"]({ cwd: dir, sessionID, callID }, { env: base });
    const result = { title: "", output: "out\n", metadata: {} };
    await plugin["tool.execute.after"]({ tool: "bash", callID }, result);
    assert.ok(result.output.endsWith("out\n"));
    return result.output.slice(0, -"out\n".length);
  };
  const vars = { ...env, MISE_TRUSTED_CONFIG_PATHS: "" };
  assert.match(await run("a", { ...vars }), untrusted);
  assert.equal(await run("a", { ...vars }), "");
  assert.match(await run("b", { ...vars }), untrusted);
  assert.equal(await run("a", { ...trusted }), "");
  assert.match(await run("a", { ...vars }), untrusted);
  // A call that fails never gets to the second hook, so the next one has it.
  const failed = { cwd: dir, sessionID: "c", callID: "failed" };
  await plugin["shell.env"](failed, { env: { ...vars } });
  assert.match(await run("c", { ...vars }), untrusted);
  // The same after a lookup that worked, in a call that fails.
  await plugin["shell.env"](failed, { env: { ...trusted } });
  assert.match(await run("c", { ...vars }), untrusted);
  // A terminal of the user, and a tool that is no shell.
  await plugin["shell.env"]({ cwd: dir }, { env: { ...vars } });
  await plugin["tool.execute.after"]({ callID: "other" }, undefined);
});

test("OpenCode 2 adds the reason to what the model reads", async (t) => {
  const { dir, env, trusted } = project(t);
  const hooks = {};
  const hook = async (name, fn) => void (hooks[name] = fn);
  const skill = { transform: async () => {} };
  // A version without tool hooks still gets the environment.
  await v2.setup({ shell: { hook }, skill });
  await v2.setup({ shell: { hook }, tool: { hook }, skill });
  const run = async (sessionID, result, status = "completed", base = env) => {
    const input = { command: "true" };
    await hooks["create.before"]({
      ...input,
      cwd: dir,
      env: { MISE_TRUSTED_CONFIG_PATHS: "", ...base },
    });
    const call = { sessionID, input, status, result };
    await hooks["execute.after"](call);
    return call.result;
  };
  assert.match((await run("a", { content: "" })).content, untrusted);
  assert.deepEqual(await run("a", { content: "x" }), { content: "x" });
  const part = { type: "text", text: "x" };
  const { content } = await run("b", { content: [part] });
  assert.match(content[0].text, untrusted);
  assert.deepEqual(content.slice(1), [part]);
  assert.match((await run("c", { output: "" })).output, untrusted);
  assert.deepEqual(await run("d", { output: { code: 0 } }), {
    output: { code: 0 },
  });
  assert.match((await run("d", { content: "" })).content, untrusted);
  assert.equal(await run("e", undefined, "error"), undefined);
  assert.match((await run("e", { content: "" })).content, untrusted);
  await run("e", undefined, "error", trusted);
  assert.match((await run("e", { content: "" })).content, untrusted);
  await hooks["execute.after"]({ input: undefined, status: "completed" });
});

test("Pi prints the reason after the output of the first command", async (t) => {
  const { dir, env, trusted } = project(t);
  // Pi provides this package to its extensions.
  const plugin = join(dir, "plugin");
  const sdk = join(plugin, "node_modules/@earendil-works/pi-coding-agent");
  cpSync(fileURLToPath(new URL("mise", import.meta.url)), plugin, {
    recursive: true,
  });
  mkdirSync(sdk, { recursive: true });
  writeFileSync(join(sdk, "package.json"), '{"type":"module","main":"i.js"}');
  writeFileSync(
    join(sdk, "i.js"),
    `export const createBashToolDefinition = (cwd, options) => options;
export const createLocalBashOperations = () => ({
  async exec(command, cwd, { env, onData }) {
    onData(Buffer.from(String(env.AGENT_PROBE)));
    if (command === "fail") throw new Error("aborted");
    return { exitCode: 0 };
  },
});
`,
  );
  const { default: pi } = await import(pathToFileURL(join(plugin, "pi.js")));
  let bash;
  pi({ registerTool: ({ operations }) => (bash = operations) });
  const run = async (base) => {
    let out = "";
    const onData = (data) => (out += data);
    assert.equal((await bash.exec("", dir, { env: base, onData })).exitCode, 0);
    return out;
  };
  const first = await run(env);
  assert.ok(first.startsWith("undefined\n"));
  assert.match(first.slice("undefined\n".length), untrusted);
  assert.equal(await run(env), "undefined");
  assert.equal(await run(trusted), "s3cr3t");
  assert.match(await run(env), /not trusted/);
  await run(trusted);
  let out = "";
  const onData = (data) => (out += data);
  await assert.rejects(bash.exec("fail", dir, { env, onData }), /aborted/);
  assert.match(out, /not trusted/);
});

test("OpenCode and Pi reuse a lookup until the config, its trust or the environment changes", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "mise agent reuse "));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const project = join(dir, "project");
  const log = join(dir, "log");
  mkdirSync(project);
  const base = {
    HOME: dir,
    MISE_DATA_DIR: join(dir, "data"),
    MISE_CONFIG_DIR: join(dir, "config"),
    MISE_CACHE_DIR: join(dir, "cache"),
    MISE_STATE_DIR: join(dir, "state"),
    MISE_CEILING_PATHS: dir,
    MISE_TRUSTED_CONFIG_PATHS: "",
    MISE_OFFLINE: "1",
    PATH: process.env.PATH,
  };
  mkdirSync(base.MISE_DATA_DIR);
  const mise = (...args) =>
    execFileSync("mise", args, { cwd: project, env: base, stdio: "ignore" });
  // The template leaves a line in the log each time mise resolves [env].
  const configure = async (value, options = "") => {
    // A file changed in the same moment as the last lookup could look unchanged.
    await setTimeout(100);
    writeFileSync(
      join(project, "mise.toml"),
      `[env]\nPROBE = { value = "{{ exec(command='echo run >>\\"$LOG\\"; echo ${value}') }}"${options} }\n`,
    );
  };
  // The first mise can fill its data directory, which the next lookup would take for a change.
  mise("env");
  const old = await v1();
  let hook;
  await v2.setup({
    shell: { hook: (_, fn) => (hook = fn) },
    skill: { transform() {} },
  });
  const adapters = {
    async v1(env) {
      const output = { env: { ...env } };
      await old["shell.env"]({ cwd: project }, output);
      return output.env.PROBE;
    },
    async v2(env) {
      const input = { cwd: project, env: { ...env } };
      await hook(input);
      return input.env.PROBE;
    },
    // What pi.js calls for each command.
    async pi(env) {
      return (await miseEnv(project, env)).env.PROBE;
    },
  };
  for (const [name, lookup] of Object.entries(adapters)) {
    // Its own variable, so no adapter reuses what another one kept.
    const env = { ...base, LOG: log, ADAPTER: name };
    const expected = async (value, runs, why) => {
      writeFileSync(log, "");
      assert.equal(await lookup(env), value, `${name}: ${why}`);
      const ran = readFileSync(log, "utf8").split("\n").length - 1;
      assert.equal(ran, runs, `${name}: ${why}`);
    };
    await configure("one");
    mise("trust");
    await expected("one", 1, "first lookup");
    await expected("one", 0, "second lookup");
    await configure("two");
    await expected("two", 1, "edited config");
    await expected("two", 0, "edited config again");
    mise("untrust");
    await expected(undefined, 0, "untrusted config");
    mise("trust");
    await configure("secret", ", redact = true");
    await expected("secret", 1, "redacted value");
    await expected("secret", 1, "redacted value again");
    assert.deepEqual(
      readdirSync(join(base.MISE_STATE_DIR, "env-cache", "agent")),
      [],
    );
  }
});
