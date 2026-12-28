import { fileURLToPath } from "node:url";
import { miseEnv, newNotices } from "./environment.js";

export default async function mise() {
  const unseen = newNotices();
  const pending = new Map();
  return {
    async config(config) {
      config.skills ??= {};
      config.skills.paths ??= [];
      config.skills.paths.push(
        fileURLToPath(new URL("./skills", import.meta.url)),
      );
    },
    async "shell.env"({ cwd, sessionID, callID }, { env }) {
      const project = await miseEnv(cwd, { ...process.env, ...env });
      Object.assign(env, project.env);
      // A terminal that the user opens has no call to add the notice to.
      if (!callID) return;
      const notice = unseen(JSON.stringify([sessionID, cwd]), project.notice);
      if (notice) pending.set(callID, notice);
    },
    async "tool.execute.after"({ callID }, result) {
      const notice = pending.get(callID);
      pending.delete(callID);
      if (notice && typeof result?.output === "string") {
        result.output = notice + result.output;
      }
    },
  };
}
