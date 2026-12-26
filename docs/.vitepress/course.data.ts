import { readFileSync } from "node:fs";
import { sidebar } from "./sidebar.ts";

export type Chapter = {
  page: string;
  files: Record<string, string>;
};

export declare const data: Chapter[];

// Each named fence replaces one file. Keep machine setup outside the
// repository and leave the platform-dependent lockfile to the reader.
export function chapters() {
  const files: Record<string, string> = {};
  return sidebar
    .find((group) => group.text === "Build a project")!
    .items!.map(({ link }) => {
      const page = link!.slice(1) + ".md";
      const source = readFileSync(
        new URL("../" + page, import.meta.url),
        "utf8",
      );
      if (page === "learn/env.md") files[".gitignore"] = "mise.local.toml\n";
      if (page !== "learn/machine.md") {
        for (const [, name, body] of source.matchAll(
          /^```(?:toml|js|yaml) \[([^\]]+)\]\n([\s\S]*?)^```/gm,
        )) {
          files[name] = body;
        }
      }
      return { page, files: { ...files } };
    });
}

export default { watch: ["../learn/*.md"], load: chapters };
