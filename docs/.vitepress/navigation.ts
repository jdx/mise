import type { SidebarItem } from "./sidebar.ts";

// The section's first group starts with its landing page. Keep the full inventory
// in sidebar.ts, including the command tree, so llms.txt sees each page once.
const sections = ["Learn", "Guides", "Concepts", "Reference", "Troubleshoot"];

function split(groups: SidebarItem[]) {
  const starts = sections.map((name) =>
    groups.findIndex((group) => group.text === name),
  );
  if (
    starts.some((start, i) => start < 0 || (i > 0 && starts[i - 1] >= start))
  ) {
    throw new Error("Missing or out-of-order documentation section");
  }
  return starts.map((start, i) => {
    const part = groups.slice(start, starts[i + 1]);
    const pages: string[] = [];
    function visit(item: SidebarItem) {
      if (item.link) pages.push(item.link);
      item.items?.forEach(visit);
    }
    part.forEach(visit);
    return { text: sections[i], link: pages[0], pages, part };
  });
}

export function navigation(groups: SidebarItem[]) {
  return split(groups).map(({ text, link, pages }) => {
    const routes = pages
      .filter((p) => !p.startsWith("/cli/"))
      .map((p) => (p.endsWith("/") ? p + "(?:index)?" : p));
    if (pages.includes("/cli/")) routes.push("/cli/.*");
    return {
      text,
      link,
      activeMatch: "^(" + routes.join("|") + ")(?:\\.html)?$",
    };
  });
}

// Expand the mapping after site data is deserialized. Serializing a full
// sidebar per page would send hundreds of copies of the CLI tree.
export function contextualSidebars(groups: SidebarItem[]) {
  const result: Record<string, SidebarItem[]> = {};
  for (const { pages, part } of split(groups)) {
    for (const page of pages) {
      const path = page.endsWith("/") ? page + "index.md" : page + ".md";
      // Keep the current guide family in view. Other families remain
      // available through the Guides landing page and top navigation.
      if (part[0].text === "Guides" && page !== pages[0]) {
        const owner = part.find((group) => contains(group, page))!;
        const related = part.filter(
          (group) =>
            group === owner ||
            group === part[0] ||
            (["Dev tools", "Managing tools"].includes(owner.text) &&
              ["Dev tools", "Managing tools"].includes(group.text)) ||
            (owner.text === "Languages" && group.text === "Cookbook"),
        );
        result[path] = related.map((group) =>
          group === owner ? { ...group, collapsed: false } : group,
        );
      } else {
        result[path] = part;
      }
    }
  }
  return result;
}

export function contains(group: SidebarItem, page: string): boolean {
  return (
    group.link === page || !!group.items?.some((item) => contains(item, page))
  );
}
