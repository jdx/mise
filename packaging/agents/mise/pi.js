import { createBashTool } from "@earendil-works/pi-coding-agent";
import { miseEnv } from "./environment.js";

export default function mise(pi) {
  const bash = createBashTool(process.cwd(), {
    spawnHook: (context) => ({
      ...context,
      env: { ...context.env, ...miseEnv(context.cwd, context.env) },
    }),
  });
  pi.registerTool({
    ...bash,
    execute: (id, params, signal, onUpdate) =>
      bash.execute(id, params, signal, onUpdate),
  });
}
