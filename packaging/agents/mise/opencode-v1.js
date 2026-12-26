import { fileURLToPath } from "node:url";
import { miseEnv } from "./environment.js";

export default async function mise() {
  return {
    async config(config) {
      config.skills ??= {};
      config.skills.paths ??= [];
      config.skills.paths.push(
        fileURLToPath(new URL("./skills", import.meta.url)),
      );
    },
    async "shell.env"({ cwd }, { env }) {
      Object.assign(env, miseEnv(cwd, { ...process.env, ...env }));
    },
  };
}
