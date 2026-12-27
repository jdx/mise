import {
  createBashToolDefinition,
  createLocalBashOperations,
} from "@earendil-works/pi-coding-agent";
import { miseEnv } from "./environment.js";

export default function mise(pi) {
  const bash = createLocalBashOperations();
  pi.registerTool(
    createBashToolDefinition(process.cwd(), {
      operations: {
        async exec(command, cwd, options) {
          const env = options.env ?? process.env;
          const project = await miseEnv(cwd, env, options.signal);
          return bash.exec(command, cwd, {
            ...options,
            env: { ...env, ...project },
          });
        },
      },
    }),
  );
}
