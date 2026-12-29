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
      const key = JSON.stringify([sessionID, cwd]);
      if (!project.notice) {
        unseen(key);
        return;
      }
      pending.set(callID, { key, notice: project.notice });
      // A call that fails, or a command of the user, is never taken out again.
      if (pending.size > 100) pending.delete(pending.keys().next().value);
    },
    async "tool.execute.after"({ callID }, result) {
      const shell = pending.get(callID);
      pending.delete(callID);
      if (!shell || typeof result?.output !== "string") return;
      const notice = unseen(shell.key, shell.notice);
      if (notice) result.output = notice + result.output;
    },
  };
}
