import { execFileSync } from "node:child_process";

// Keep values (including secrets) out of command strings, logs and the agent's
// own process environment. A failed lookup must leave the command usable.
export function miseEnv(cwd, env) {
  try {
    const json = execFileSync("mise", ["env", "--json"], {
      cwd,
      env: { ...env, MISE_YES: "0", MISE_AUTO_INSTALL: "0" },
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
      timeout: 10000,
    });
    return JSON.parse(json);
  } catch {
    return {};
  }
}
