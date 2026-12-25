import assert from "node:assert/strict";
import { test } from "node:test";
import { description, excludedFromLlms, index, markdownUrl } from "./llms.ts";

test("the description is the whole frontmatter value", () => {
  const long = `Install tools ${"and more tools ".repeat(30)}for a project.`;
  assert.equal(
    description(`---\ndescription: "${long}"\n---\n\n# Guide\n\nLead.\n`),
    long,
  );
});

test("a description can be quoted either way, or not at all", () => {
  for (const [written, expected] of [
    [`"Use \\"mise.toml\\" for a project."`, `Use "mise.toml" for a project.`],
    [`'It''s the project''s config.'`, "It's the project's config."],
    ["Plain text: with a colon.", "Plain text: with a colon."],
  ]) {
    assert.equal(
      description(
        `---\r\noutline: [2, 3]\r\ndescription: ${written}\r\n---\r\n\r\n# Guide\r\n`,
      ),
      expected,
    );
  }
});

test("a page without a description has none", () => {
  assert.equal(description("# Guide\n\nLead paragraph.\n"), undefined);
  assert.equal(description("---\noutline: 2\n---\n\n# Guide\n"), undefined);
  // The word in the body is not frontmatter.
  assert.equal(
    description("---\noutline: 2\n---\n\ndescription: not this\n"),
    undefined,
  );
});

test("a page's link is its Markdown file", () => {
  assert.equal(markdownUrl("/demo"), "https://mise.jdx.dev/demo.md");
  assert.equal(
    markdownUrl("/dev-tools/"),
    "https://mise.jdx.dev/dev-tools/index.md",
  );
  assert.equal(
    markdownUrl("/dev-tools/backends/aqua"),
    "https://mise.jdx.dev/dev-tools/backends/aqua.md",
  );
});

test("the index lists the CLI overview in place of every command page", () => {
  const out = index(
    [
      {
        text: "Tasks",
        link: "/tasks/",
        items: [{ text: "TOML tasks", link: "/tasks/toml-tasks" }],
      },
      { text: "Elsewhere", items: [{ text: "GitHub", link: "https://x.y" }] },
      {
        text: "CLI reference",
        items: [
          { text: "CLI overview", link: "/cli/" },
          {
            text: "mise tasks",
            link: "/cli/tasks",
            items: [{ text: "mise tasks add", link: "/cli/tasks/add" }],
          },
        ],
      },
    ],
    { name: "mise", tagline: "One CLI" },
    (link) => `About ${link}.`,
  );
  assert.equal(
    out.slice(out.indexOf("## ")),
    `## Tasks

- [Tasks](https://mise.jdx.dev/tasks/index.md): About /tasks/.
- [TOML tasks](https://mise.jdx.dev/tasks/toml-tasks.md): About /tasks/toml-tasks.

## CLI reference

- [CLI overview](https://mise.jdx.dev/cli/index.md): About /cli/. Each of the 2 commands and subcommands has a page it links to, such as [mise tasks](https://mise.jdx.dev/cli/tasks.md).
`,
  );
  assert.ok(out.startsWith("# mise\n\n> One CLI\n\n"));
});

test("pages in excludedFromLlms are omitted from the index", () => {
  assert.ok(excludedFromLlms.has("/mise-en-place"));
  const out = index(
    [
      {
        text: "About",
        items: [
          { text: "About mise", link: "/about" },
          { text: "mise run: the song", link: "/mise-en-place" },
        ],
      },
      {
        text: "Only excluded",
        items: [{ text: "mise run: the song", link: "/mise-en-place" }],
      },
    ],
    { name: "mise", tagline: "One CLI" },
    (link) => `About ${link}.`,
  );
  assert.equal(
    out.slice(out.indexOf("## ")),
    `## About

- [About mise](https://mise.jdx.dev/about.md): About /about.
`,
  );
});
