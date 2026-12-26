import { execFile } from "node:child_process";
import { promisify } from "node:util";

const run = promisify(execFile);

// Keep values (including secrets) out of command strings, logs and the agent's
// own process environment. A failed lookup must leave the command usable.
export async function miseEnv(cwd, env, signal) {
  try {
    const lookup = run("mise", ["env", "--json", "--require-trust"], {
      cwd,
      env: {
        ...env,
        __MISE_REQUIRE_EXPLICIT_TRUST: "agent",
        MISE_CD: undefined,
        MISE_YES: "0",
        MISE_AUTO_INSTALL: "0",
      },
      signal,
      timeout: 10000,
      killSignal: "SIGKILL",
    });
    lookup.child.stdin.end();
    const { stdout } = await lookup;
    return JSON.parse(stdout);
  } catch {
    signal?.throwIfAborted();
    return {};
  }
}
