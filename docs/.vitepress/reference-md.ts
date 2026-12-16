// Writes the mise.toml reference as Markdown: docs/public/configuration/reference.md
// and a file for each top-level section under docs/public/configuration/reference/.
//
// The reference page fills itself in with a script, so these files are what a
// reader that runs none gets. The site serves them as they are, llms.txt links
// to them, and build/agent_docs packs them into mise's own skill. That last use
// is why they are committed: `cargo build` cannot run this.
//
// Run via `mise run render:llms`.

import {
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { referenceKeys, referenceMarkdown } from "../config-reference.data.ts";

const configDir = dirname(fileURLToPath(import.meta.url));
const repoDir = resolve(configDir, "../..");
const outDir = resolve(repoDir, "docs/public");

function main() {
  // referenceKeys reads schema/mise.json relative to the working directory.
  process.chdir(repoDir);
  const files = referenceMarkdown(referenceKeys((s) => s));
  let written = 0;
  for (const [path, content] of files) {
    const file = resolve(outDir, path);
    mkdirSync(dirname(file), { recursive: true });
    let current: string | undefined;
    try {
      current = readFileSync(file, "utf8");
    } catch {
      current = undefined;
    }
    if (current !== content) {
      writeFileSync(file, content);
      written++;
    }
  }
  // A section the schema no longer has leaves no file behind.
  const sections = resolve(outDir, "configuration/reference");
  let removed = 0;
  for (const name of readdirSync(sections)) {
    if (name.endsWith(".md") && !files.has(`configuration/reference/${name}`)) {
      rmSync(resolve(sections, name));
      removed++;
    }
  }
  console.log(
    `wrote the mise.toml reference to ${outDir}/configuration (${files.size} files, ${written} changed, ${removed} removed)`,
  );
}

if (import.meta.main) main();
