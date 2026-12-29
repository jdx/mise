import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { promisify } from "node:util";

const run = promisify(execFile);

// Say why the lookup failed. mise's own error can quote the config, and with it
// a secret, so only recognize it here and never repeat it.
function reason(err, cwd) {
  const stderr = String(err.stderr ?? "");
  if (err.code === "ENOENT") {
    // The same code as for a missing directory, which the command reports.
    return existsSync(cwd)
      ? "`mise` could not be started. Check that it is installed and on the agent's PATH."
      : undefined;
  }
  if (err.killed && !err.code) {
    return "`mise env` took longer than 10 seconds. Run `mise doctor` to check the setup.";
  }
  if (stderr.includes("are not trusted")) {
    return "the mise config is not trusted. Ask the user to review it and to run `mise trust`.";
  }
  if (stderr.includes("unexpected argument '--require-trust'")) {
    return "this version of mise is too old for the plugin. Ask the user to update mise.";
  }
  return "`mise env` failed. Run `mise doctor` to see why.";
}

// Remember what was said last under each key, and return only what is new. An
// agent runs many commands in a project, and one message is enough for all.
export function newNotices() {
  const last = new Map();
  return (key, notice) => {
    const known = last.get(key) === notice;
    if (notice) last.set(key, notice);
    else last.delete(key);
    return known ? undefined : notice;
  };
}

// Keep values (including secrets) out of command strings, logs and the agent's
// own process environment. A failed lookup must leave the command usable, and
// `notice` says why the command runs without the project's environment.
export async function miseEnv(cwd, env, signal) {
  try {
    // Node can pass the first spelling of a duplicate Windows key.
    const clean = Object.fromEntries(
      Object.entries(env).filter(
        ([key]) =>
          !/^(MISE_CD|__MISE_REQUIRE_EXPLICIT_TRUST|MISE_YES|MISE_AUTO_INSTALL)$/i.test(
            key,
          ),
      ),
    );
    const lookup = run("mise", ["env", "--json", "--require-trust"], {
      cwd,
      env: {
        ...clean,
        __MISE_REQUIRE_EXPLICIT_TRUST: "agent",
        MISE_YES: "0",
        MISE_AUTO_INSTALL: "0",
      },
      signal,
      timeout: 10000,
      killSignal: "SIGKILL",
    });
    lookup.child.stdin.end();
    const { stdout } = await lookup;
    return { env: JSON.parse(stdout) };
  } catch (err) {
    signal?.throwIfAborted();
    const why = reason(err, cwd);
    return {
      env: {},
      notice:
        why &&
        `mise did not load this project's tools and environment: ${why}\n`,
    };
  }
}
