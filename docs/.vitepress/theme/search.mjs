// Reorders what Algolia returns before DocSearch draws it.
//
// The index holds a record for each heading and paragraph of the docs next to
// one for each tool in the registry. DocSearch shows the first five per group
// in Algolia's order, so a page whose title matches fills all five rows with
// its own sections, tools named like a topic come before the topic, and the
// generated CLI reference buries the guides. This gives guides, commands and
// tools a group each, and ranks a page's title above its sections.

// Headings that every generated CLI page has; the page's title says more.
const GENERIC_HEADINGS = new Set([
  "arguments",
  "flags",
  "global flags",
  "subcommands",
  "examples",
  "usage",
  "related documentation",
]);

const STOP_WORDS = new Set(
  "a an the i my do does how what where why when is are can to of in for with on and or it".split(
    " ",
  ),
);

// Whole searches whose page is titled in other words.
const SYNONYMS = new Map([
  ["wrong version", "guided diagnosis"],
  ["command not found", "guided diagnosis"],
  ["new project", "learn mise"],
  ["existing project", "join a project"],
  ["migrate", "switch to mise"],
  ["task graph", "mise.toml playground"],
  ["precedence", "explore a project"],
  ["env var", "environment variables"],
  ["env vars", "environment variables"],
  [".env", "env file"],
  ["dotenv", "env file"],
  ["ci", "continuous integration"],
  ["profiles", "config environments"],
  ["mise_env", "config environments"],
  ["mise x", "mise exec"],
  ["install mise", "installing mise"],
  ["uninstall mise", "uninstalling"],
  ["update mise", "updating mise"],
]);

const GROUPS = {
  guides: "Documentation",
  commands: "Commands",
  tools: "Tools",
};

/** Lowercases, and drops the anchor mark and punctuation around words. */
function normalize(text) {
  return (text ?? "")
    .replace(/<[^>]*>/g, " ")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, " ")
    .trim();
}

function contentWords(text) {
  return text.split(/\s+/).filter((word) => word && !STOP_WORDS.has(word));
}

/** The searches to run for what the reader typed, starting with exactly that. */
export function searchesFor(query) {
  const typed = query.trim().toLowerCase();
  const synonym = SYNONYMS.get(typed);
  if (synonym) return [query, synonym];

  // `MISE_NODE_COMPILE` is the variable of the `node.compile` setting, and the
  // settings page lists settings by name.
  const setting = typed.match(/^mise_([a-z0-9_]+)$/)?.[1];
  if (setting) return [query, setting];

  const searches = [query];
  const words = typed.split(/\s+/);
  if (words[0] !== "mise" && words.includes("mise")) {
    searches.push(words.filter((word) => word !== "mise").join(" "));
  }
  const content = contentWords(typed);
  if (content.length > 0 && content.length < words.length) {
    searches.push(content.join(" "));
  }
  return searches;
}

function kindOf(hit) {
  const { hostname, pathname } = new URL(hit.url, "https://mise.jdx.dev");
  if (hostname !== "mise.jdx.dev" || pathname.startsWith("/tools/")) {
    return "tools";
  }
  return pathname.startsWith("/cli/") ? "commands" : "guides";
}

// Titles of experimental features end in a badge that reads "experimental".
function headingsOf(hit) {
  return [1, 2, 3, 4, 5, 6]
    .map((level) => normalize(hit.hierarchy[`lvl${level}`]))
    .filter(Boolean)
    .map((heading) => heading.replace(/ experimental$/, ""));
}

function singular(word) {
  return word.length > 3 ? word.replace(/s$/, "") : word;
}

function hasWords(words, text) {
  const inText = text.split(" ").map(singular);
  return (
    words.length > 0 && words.every((word) => inText.includes(singular(word)))
  );
}

/** Whether each word starts a word of the text, as in "templ" and "Templates". */
function hasPrefixes(words, text) {
  const inText = text.split(" ");
  return (
    words.length > 0 &&
    words.every((word) =>
      inText.some((other) => other.startsWith(singular(word))),
    )
  );
}

/** Higher is better. One point is one place in Algolia's own order. */
function score(hit, position, query) {
  const phrase = normalize(query);
  const wantsCommand = phrase.startsWith("mise ");
  const topic = phrase.replace(/^mise /, "");
  const words = contentWords(topic);
  const headings = headingsOf(hit);
  const fullTitle = headings[0] ?? "";
  const title = fullTitle.replace(/^mise /, "");
  const heading = headings.at(-1) ?? "";

  let points = -position;
  if (hit.type === "lvl1") {
    if (title === topic) points += 105;
    else if (singular(title) === singular(topic)) points += 100;
    else if (hasWords(words, fullTitle)) points += 65;
    else if (hasPrefixes(words, fullTitle)) points += 45;
  } else if (GENERIC_HEADINGS.has(heading)) {
    points -= 40;
  } else if (hit.type === "content") {
    points -= 10;
  } else if (singular(heading) === singular(topic)) {
    points += 60;
  } else if (hasPrefixes(words, heading)) {
    points += 25;
  } else if (hasPrefixes(words, `${fullTitle} ${heading}`)) {
    points += 15;
  }

  const kind = kindOf(hit);
  if (kind === "commands") points += wantsCommand ? 40 : -30;
  if (kind === "tools") points -= 80;
  if (hit.url.includes("/mise-cookbook/")) points -= 10;
  return points;
}

// DocSearch reads the group's name from the highlighted copy when there is one.
function inGroup(hit) {
  const lvl0 = GROUPS[kindOf(hit)];
  const grouped = { ...hit, hierarchy: { ...hit.hierarchy, lvl0 } };
  if (hit._highlightResult?.hierarchy) {
    grouped._highlightResult = {
      ...hit._highlightResult,
      hierarchy: {
        ...hit._highlightResult.hierarchy,
        lvl0: { value: lvl0, matchLevel: "none", matchedWords: [] },
      },
    };
  }
  return grouped;
}

/** Merges the hits of several searches, best first. */
export function rankHits(lists) {
  const best = new Map();
  for (const { query, hits } of lists) {
    hits.forEach((hit, position) => {
      const points = score(hit, position, query);
      const earlier = best.get(hit.url);
      if (!earlier || points > earlier.points) {
        best.set(hit.url, { hit, points });
      }
    });
  }
  const byPoints = (a, b) => b.points - a.points;

  // Each further hit from one page counts less, so it cannot fill the list.
  const hitsPerPage = new Map();
  return [...best.values()]
    .sort(byPoints)
    .map(({ hit, points }) => {
      const page = hit.url.split("#")[0];
      const earlier = hitsPerPage.get(page) ?? 0;
      hitsPerPage.set(page, earlier + 1);
      return { hit, points: points - earlier * 30 };
    })
    .sort(byPoints)
    .map(({ hit }) => inGroup(hit));
}

/** Wraps the Algolia client that DocSearch searches with. */
export function rankedSearchClient(client) {
  return {
    ...client,
    async search(params, ...rest) {
      const request = params?.requests?.[0];
      if (!request?.query || params.requests.length !== 1) {
        return client.search(params, ...rest);
      }

      const extra = { ...request, analytics: false, clickAnalytics: false };
      const facetFilters = [request.facetFilters ?? []].flat();
      const requests = searchesFor(request.query).flatMap((query, index) => [
        // DocSearch reports clicks against the first one's query ID.
        { ...(index === 0 ? request : extra), query, hitsPerPage: 60 },
        // Every tool is a page title to Algolia, and tools can fill the first
        // request, so ask for sections separately.
        {
          ...extra,
          query,
          hitsPerPage: 40,
          facetFilters: [...facetFilters, "type:-lvl1"],
        },
      ]);
      // A sentence rarely has all of its words in one section.
      const words = contentWords(request.query.trim().toLowerCase());
      if (words.length > 2) {
        requests.push({
          ...extra,
          query: words.join(" "),
          optionalWords: words,
          hitsPerPage: 30,
        });
      }

      let results;
      try {
        ({ results } = await client.search({ ...params, requests }, ...rest));
      } catch {
        return client.search(params, ...rest);
      }
      const hits = rankHits(
        results.map((result, index) => ({
          query: requests[index].query,
          hits: result.hits,
        })),
      );
      const nbHits = Math.max(...results.map((result) => result.nbHits));
      return { results: [{ ...results[0], hits, nbHits }] };
    },
  };
}
