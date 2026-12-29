import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { miseEnv, newNotices } from "./environment.js";

export default {
  id: "mise",
  async setup(ctx) {
    const unseen = newNotices();
    // The shell hook does not say which tool call it is for, but both hooks get
    // the command.
    const pending = new Map();
    await ctx.shell.hook("create.before", async ({ command, cwd, env }) => {
      const project = await miseEnv(cwd, { ...process.env, ...env });
      Object.assign(env, project.env);
      pending.set(command, { cwd, notice: project.notice });
      // A shell that no tool call started is never taken out again.
      if (pending.size > 100) pending.delete(pending.keys().next().value);
    });
    await ctx.tool?.hook?.("execute.after", (call) => {
      const shell = pending.get(call.input?.command);
      if (!shell) return;
      pending.delete(call.input.command);
      const key = JSON.stringify([call.sessionID, shell.cwd]);
      if (!shell.notice) {
        unseen(key);
        return;
      }
      // Without a text to add it to, such as in a failed call, the next one has it.
      const result =
        call.status === "completed" && withNotice(call.result, shell.notice);
      if (result && unseen(key, shell.notice)) call.result = result;
    });

    const path = fileURLToPath(
      new URL("./skills/mise/SKILL.md", import.meta.url),
    );
    const [, metadata, content] = readFileSync(path, "utf8").split(/^---$/m);
    const description = metadata.match(/^description: (.+)$/m)[1];
    await ctx.skill.transform((skills) => {
      if (!skills.list().some((skill) => skill.name === "mise")) {
        skills.add({ id: "mise", name: "mise", description, path, content });
      }
    });
  },
};

// The model reads `content`, or `output` where a tool has no content.
function withNotice(result, notice) {
  const { content, output } = result;
  if (typeof content === "string") {
    return { ...result, content: notice + content };
  }
  if (Array.isArray(content)) {
    return { ...result, content: [{ type: "text", text: notice }, ...content] };
  }
  if (content === undefined && typeof output === "string") {
    return { ...result, output: notice + output };
  }
}
