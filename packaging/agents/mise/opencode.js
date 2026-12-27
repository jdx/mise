import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { miseEnv } from "./environment.js";

export default {
  id: "mise",
  async setup(ctx) {
    await ctx.shell.hook("create.before", async ({ cwd, env }) => {
      Object.assign(env, await miseEnv(cwd, { ...process.env, ...env }));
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
