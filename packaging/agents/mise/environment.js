import { execFileSync } from "node:child_process";

// Keep values (including secrets) out of command strings, logs and the agent's
// own process environment. A failed lookup must leave the command usable.
export function miseEnv(cwd, env) {
  try {
    // Require explicit trust as in mise's MCP server. Older versions
    // can treat even CI=0 as consent, so omit CI from the lookup only.
    const lookupEnv = {
      ...env,
      __MISE_REQUIRE_EXPLICIT_TRUST: "1",
      MISE_YES: "0",
      MISE_AUTO_INSTALL: "0",
    };
    delete lookupEnv.CI;
    const json = execFileSync("mise", ["env", "--json"], {
      cwd,
      env: lookupEnv,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
      timeout: 10000,
    });
    return JSON.parse(json);
  } catch {
    return {};
  }
}
