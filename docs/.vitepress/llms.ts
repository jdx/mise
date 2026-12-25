// Generates docs/public/llms.txt, a machine-readable index of the docs served
// at https://mise.jdx.dev/llms.txt. Coding agents fetch this path to discover
// what documentation exists before deciding what to read.
//
// The page list comes from the VitePress sidebar and each description is the
// `description` of the page's own frontmatter, so the index cannot describe a
// page differently from how the page describes itself. Every link is to the
// page's Markdown file, which build/agent_docs writes for each page. The index
// leaves out the command pages: there is one for each command and subcommand,
// and the CLI overview it does list links to them.
//
// build/agent_docs also reads this file. It is the `index.md` of the docs that
// mise's own skill holds, and it gives `llms-full.txt` its order.
//
// Run via `mise run render:llms`.

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { sidebar, type SidebarItem } from "./sidebar.ts";

const configDir = dirname(fileURLToPath(import.meta.url));
const docsDir = resolve(configDir, "..");
const outFile = resolve(docsDir, "public/llms.txt");

// Matches the canonical URL built in config.ts.
const SITE_URL = "https://mise.jdx.dev";

const CLI_OVERVIEW = "/cli/";

/** Sidebar links kept on the website but omitted from llms.txt and agent docs. */
export const excludedFromLlms = new Set(["/mise-en-place"]);

/** `/dev-tools/` -> `dev-tools/index.md`, `/demo` -> `demo.md` */
function markdownPath(link: string): string {
  const rel = link.replace(/^\//, "").replace(/#.*$/, "");
  return rel === "" || rel.endsWith("/") ? `${rel}index.md` : `${rel}.md`;
}

/** `/demo` -> `https://mise.jdx.dev/demo.md`, the page as Markdown. */
export function markdownUrl(link: string): string {
  return `${SITE_URL}/${markdownPath(link)}`;
}

/** The `description` in a page's frontmatter, whole. */
export function description(markdown: string): string | undefined {
  const frontmatter = markdown.match(/^---\r?\n([\s\S]*?)\r?\n---\r?\n/)?.[1];
  const value = frontmatter?.match(/^description:[ \t]*(.+?)[ \t]*$/m)?.[1];
  if (!value) return undefined;
  let text = value;
  if (value.startsWith('"')) {
    // A double-quoted YAML scalar on one line uses the escapes JSON does.
    text = JSON.parse(value);
  } else if (value.startsWith("'") && value.endsWith("'")) {
    text = value.slice(1, -1).replaceAll("''", "'");
  }
  return text.replace(/\s+/g, " ").trim() || undefined;
}

type Entry = { text: string; link: string };

function flatten(items: SidebarItem[], into: Entry[] = []): Entry[] {
  for (const item of items) {
    if (item.link?.startsWith("/"))
      into.push({ text: item.text, link: item.link });
    if (item.items) flatten(item.items, into);
  }
  return into;
}

/** The index for a sidebar, with `describe` giving each page's description. */
export function index(
  groups: SidebarItem[],
  header: { name: string; tagline: string },
  describe: (link: string) => string,
): string {
  const sections: string[] = [];
  for (const group of groups) {
    const entries = flatten(group.items ?? []);
    if (group.link?.startsWith("/")) {
      entries.unshift({ text: group.text, link: group.link });
    }
    const commands = entries.filter(
      ({ link }) => link.startsWith(CLI_OVERVIEW) && link !== CLI_OVERVIEW,
    );
    const lines = entries
      .filter(
        (entry) =>
          !commands.includes(entry) && !excludedFromLlms.has(entry.link),
      )
      .map(({ text, link }) => {
        const pages =
          link === CLI_OVERVIEW && commands.length > 0
            ? ` Each of the ${commands.length} commands and subcommands has a page it links to, such as [${commands[0].text}](${markdownUrl(commands[0].link)}).`
            : "";
        return `- [${text}](${markdownUrl(link)}): ${describe(link)}${pages}`;
      });
    if (lines.length === 0) continue;
    sections.push(`## ${group.text}\n\n${lines.join("\n")}`);
  }
  return `# ${header.name}

> ${header.tagline}

Each link is a page of the mise documentation as Markdown.
${SITE_URL}/llms-full.txt has every page in one file. mise also holds these
pages for the version that is installed, as a skill for coding agents:
\`mise skills ls\` prints where.

${sections.join("\n\n")}
`;
}

function main() {
  const describe = (link: string) => {
    const file = resolve(docsDir, markdownPath(link));
    const text = description(readFileSync(file, "utf8"));
    if (!text) {
      throw new Error(
        `${file} has no description in its frontmatter, which llms.txt lists it with`,
      );
    }
    return text;
  };

  // The llms.txt format wants a title and a one-line summary. Both already exist
  // as the docs homepage hero, so take them from there rather than writing a
  // second description that can disagree with the site.
  const home = readFileSync(resolve(docsDir, "index.md"), "utf8");
  const hero = (key: string): string => {
    const match = home.match(new RegExp(`^\\s{2}${key}:\\s*(.+)$`, "m"));
    if (!match) throw new Error(`docs/index.md has no hero.${key}`);
    return match[1].trim().replace(/^["']|["']$/g, "");
  };

  const out = index(
    sidebar,
    { name: hero("name"), tagline: hero("tagline") },
    describe,
  );
  writeFileSync(outFile, out);

  const pages = out.split("\n").filter((l) => l.startsWith("- ")).length;
  console.log(`wrote ${outFile} (${pages} pages, ${out.length} bytes)`);
}

if (import.meta.main) main();
