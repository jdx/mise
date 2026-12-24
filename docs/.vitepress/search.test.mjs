import assert from "node:assert/strict";
import { test } from "node:test";
import { rankHits, rankedSearchClient, searchesFor } from "./theme/search.mjs";

const hit = (path, type, ...headings) => ({
  objectID: `${path}:${type}`,
  url: new URL(path, "https://mise.jdx.dev").href,
  type,
  hierarchy: Object.fromEntries([
    ["lvl0", "Documentation"],
    ...headings.map((heading, index) => [`lvl${index + 1}`, heading]),
  ]),
});
const tool = (name) => ({
  ...hit("/", "lvl1", name),
  objectID: `tool:${name}`,
  url: `https://mise-versions.jdx.dev/tools/${name}`,
});
const rank = (query, hits) =>
  rankHits([{ query, hits }]).map(({ url }) =>
    url.replace("https://mise.jdx.dev", ""),
  );

test("ranks a page above tools named like it", () => {
  assert.deepEqual(
    rank("task", [tool("task"), hit("/tasks/", "lvl1", "Tasks")]),
    ["/tasks/", "https://mise-versions.jdx.dev/tools/task"],
  );
});

test("one page does not fill the list with its own sections", () => {
  assert.deepEqual(
    rank("hooks", [
      hit("/hooks.html#hooks", "lvl1", "Hooks"),
      hit("/hooks.html#define-a-hook", "lvl2", "Hooks", "Define a hook"),
      hit("/hooks.html#enter", "lvl2", "Hooks", "Enter hook"),
      hit("/bootstrap.html#hooks", "lvl2", "Bootstrap", "Hooks"),
    ]),
    [
      "/hooks.html#hooks",
      "/bootstrap.html#hooks",
      "/hooks.html#define-a-hook",
      "/hooks.html#enter",
    ],
  );
});

test("ranks commands first only when the search starts with mise", () => {
  const hits = [
    hit("/cli/bootstrap/packages/nix.html", "lvl1", "mise bootstrap nix"),
    hit("/bootstrap/packages/nix.html", "lvl1", "Nix packages"),
  ];
  assert.equal(rank("nix", hits)[0], "/bootstrap/packages/nix.html");
  assert.equal(
    rank("mise use", [
      hit("/dev-tools/", "lvl2", "Dev Tools", "mise use"),
      hit("/cli/use.html", "lvl1", "mise use"),
    ])[0],
    "/cli/use.html",
  );
});

test("a record that two searches find is listed once", () => {
  const page = hit("/environments/", "lvl1", "Environments");
  const ranked = rankHits([
    { query: "env vars", hits: [page] },
    { query: "environment variables", hits: [page] },
  ]);
  assert.equal(ranked.length, 1);
});

test("names the group in the highlighted copy too", () => {
  const command = {
    ...hit("/cli/use.html", "lvl1", "mise use"),
    _highlightResult: { hierarchy: { lvl0: { value: "Documentation" } } },
  };
  const [ranked] = rankHits([{ query: "use", hits: [command] }]);
  assert.equal(ranked.hierarchy.lvl0, "Commands");
  assert.equal(ranked._highlightResult.hierarchy.lvl0.value, "Commands");
});

test("adds searches in the words the docs use", () => {
  assert.deepEqual(searchesFor("tasks"), ["tasks"]);
  assert.deepEqual(searchesFor("env vars"), [
    "env vars",
    "environment variables",
  ]);
  assert.deepEqual(searchesFor("MISE_JOBS"), ["MISE_JOBS", "jobs"]);
  assert.deepEqual(searchesFor("how do I upgrade node"), [
    "how do I upgrade node",
    "upgrade node",
  ]);
});

test("the client keeps the first request's query ID and filters", async () => {
  const sent = [];
  const client = rankedSearchClient({
    async search({ requests }) {
      sent.push(...requests);
      return {
        results: requests.map((_, index) => ({
          queryID: `id-${index}`,
          nbHits: index,
          hits: [],
        })),
      };
    },
  });
  const { results } = await client.search({
    requests: [
      { query: "tasks", clickAnalytics: true, facetFilters: ["lang:en-US"] },
    ],
  });
  assert.equal(results.length, 1);
  assert.equal(results[0].queryID, "id-0");
  assert.equal(sent[0].clickAnalytics, true);
  for (const request of sent) {
    assert.equal(request.facetFilters[0], "lang:en-US");
  }
  for (const request of sent.slice(1)) {
    assert.equal(request.analytics, false);
    assert.equal(request.clickAnalytics, false);
  }
});

test("falls back to the plain search when the wider one fails", async () => {
  const client = rankedSearchClient({
    async search({ requests }) {
      if (requests.length > 1) throw new Error("refused");
      return { results: [{ hits: ["plain"] }] };
    },
  });
  const { results } = await client.search({ requests: [{ query: "tasks" }] });
  assert.deepEqual(results[0].hits, ["plain"]);
});
