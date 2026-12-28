import {
  createBashToolDefinition,
  createLocalBashOperations,
} from "@earendil-works/pi-coding-agent";
import { miseEnv, newNotices } from "./environment.js";

export default function mise(pi) {
  const bash = createLocalBashOperations();
  const unseen = newNotices();
  pi.registerTool(
    createBashToolDefinition(process.cwd(), {
      operations: {
        async exec(command, cwd, options) {
          const env = options.env ?? process.env;
          const project = await miseEnv(cwd, env, options.signal);
          const notice = unseen(cwd, project.notice);
          if (notice) options.onData?.(Buffer.from(notice));
          return bash.exec(command, cwd, {
            ...options,
            env: { ...env, ...project.env },
          });
        },
      },
    }),
  );
}
