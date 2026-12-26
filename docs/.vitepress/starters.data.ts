import { readFileSync } from "node:fs";
import { archive, namedFiles } from "./project-archive.ts";

export function starters() {
  const source = readFileSync(
    new URL("../learn/starters.md", import.meta.url),
    "utf8",
  );
  return Object.fromEntries(
    source
      .split(/^## /m)
      .slice(1)
      .map((section) => {
        const name = section.match(/<StarterDownload name="(\w+)" \/>/)?.[1];
        const files = namedFiles(section);
        if (!name || !files["mise.toml"])
          throw new Error("Incomplete starter: " + section.split("\n")[0]);
        return [name, { zip: archive(files), config: files["mise.toml"] }];
      }),
  );
}
export declare const data: Record<string, { zip: string; config: string }>;
export default { watch: ["../learn/starters.md"], load: starters };
