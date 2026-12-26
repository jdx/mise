import { readFileSync } from "node:fs";
import { archive, namedFiles } from "./project-archive.ts";
import { sidebar } from "./sidebar.ts";

export type Chapter = {
  page: string;
  zip: string;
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
      const machine = page === "learn/machine.md";
      const additions = namedFiles(source);
      if (!machine) Object.assign(files, additions);
      const bundle: Record<string, string> = {
        "README.md":
          "# Hello\n\nContinue at https://mise.jdx.dev/" +
          page.replace(/\.md$/, ".html") +
          "\n\nRun commands in hello/. Review the files before trusting them.\n",
      };
      for (const [name, body] of Object.entries(files))
        bundle["hello/" + name] = body;
      if (!Object.keys(files).length)
        bundle["hello/README.md"] = "Run the first chapter's commands here.\n";
      if (machine) bundle["machine/mise.toml"] = additions["mise.toml"];
      return { page, files: { ...files }, zip: archive(bundle) };
    });
}

export default { watch: ["../learn/*.md"], load: chapters };
