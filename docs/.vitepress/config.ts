import { socialCard, writeSocialCard } from "./social-images.mjs";
import { pageDescription } from "./social-descriptions.mjs";
import { showreelFiles } from "./showreel.data";
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type MarkdownIt from "markdown-it";
import { defineConfig } from "vitepress";
import { sidebar } from "./sidebar";
import { pageRedirects, redirectStub, stubFile } from "./redirects.mjs";
import { releaseNotesPlugin } from "@jdxcode/docs-releases/vitepress";
import {
  groupIconMdPlugin,
  groupIconVitePlugin,
} from "vitepress-plugin-group-icons";
import { tabsMarkdownPlugin } from "vitepress-plugin-tabs";
import { withMermaid } from "vitepress-plugin-mermaid";
import kdlGrammar from "./grammars/kdl.tmLanguage.json";
import miseTomlGrammar from "./grammars/mise-toml.tmLanguage.json";

const configDir = dirname(fileURLToPath(import.meta.url));
const cargoToml = readFileSync(resolve(configDir, "../../Cargo.toml"), "utf8");
const versionMatch = cargoToml.match(
  /^\[package\][\s\S]*?^\s*version\s*=\s*"([^"]+)"/m,
);
if (!versionMatch) {
  console.warn("Unable to find package version in Cargo.toml");
}
const latestVersion = versionMatch?.[1] ?? "0.0.0";
const siteUrl = "https://mise.jdx.dev";
// Vite's default browser targets make esbuild lower destructuring, which
// esbuild 0.28 refuses to do for the older browsers in that list.
const esbuildTarget = "es2022";
// Keep in sync with --vp-c-brand-1 in theme/custom.css and theme_color in
// public/site.webmanifest so browser chrome matches the installed-app chrome.
const brandColor = "#8B2252";
const siteDescription =
  "mise installs a project's tools, sets its environment variables, and runs its tasks from one mise.toml, and can set up whole machines with packages and dotfiles.";

// `foo/index.md` publishes as `foo/`, everything else as `foo/bar.html`. Anchor
// the index match on the leading slash so `guide/myindex.md` keeps its name.
const pageUrl = (relativePath: string) =>
  `${siteUrl}/${relativePath}`
    .replace(/\/index\.md$/, "/")
    .replace(/\.md$/, ".html");

// Link previews that play video (Discord, iMessage, Telegram, Slack) use the
// rendered showreel through og:video; X ignores og:video and keeps the large
// image card. Builds without a render leave the tags out, and the homepage
// stays a website.
type HeadTag = [string, Record<string, string>];
function showreelVideoTags(): HeadTag[] {
  const showreel = showreelFiles();
  if (!showreel) return [];
  const url = `${siteUrl}${showreel.src}`;
  return [
    ["meta", { property: "og:video", content: url }],
    ["meta", { property: "og:video:secure_url", content: url }],
    ["meta", { property: "og:video:type", content: "video/mp4" }],
    ["meta", { property: "og:video:width", content: "1920" }],
    ["meta", { property: "og:video:height", content: "1080" }],
  ];
}

// VitePress writes an `application/ld+json` body through as raw HTML, so a page
// whose title or description contains `</script>` would otherwise break out of
// the tag. JSON allows `\u003c` anywhere `<` is legal.
const ldJson = (data: unknown) => JSON.stringify(data).replace(/</g, "\\u003c");
const publicSchemas = [
  "mise.json",
  "mise.plugin.json",
  "mise-task.json",
  "mise-settings.json",
  "mise-registry-tool.json",
];

/** Return whether VitePress emitted a documentation container with no content. */
function hasEmptyDocContainer(html: string) {
  const divPattern = /<div\b[^>]*\sclass="([^"]*)"[^>]*>/g;
  for (const match of html.matchAll(divPattern)) {
    if (!match[1].split(/\s+/).includes("vp-doc")) continue;

    let content = html.slice((match.index ?? 0) + match[0].length).trimStart();
    while (content.startsWith("<!--")) {
      const commentEnd = content.indexOf("-->");
      if (commentEnd === -1) return false;
      content = content.slice(commentEnd + 3).trimStart();
    }
    return content.startsWith("</div>");
  }
  return false;
}

/** Fail the build when server-side rendering leaves a documentation page empty. */
function assertNoEmptyDocPages(outDir: string) {
  const emptyPages: string[] = [];

  /** Recursively inspect generated HTML files beneath the output directory. */
  function visit(dir: string) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = join(dir, entry.name);
      if (entry.isDirectory()) {
        visit(path);
      } else if (entry.name.endsWith(".html")) {
        const html = readFileSync(path, "utf8");
        if (hasEmptyDocContainer(html)) {
          emptyPages.push(relative(outDir, path));
        }
      }
    }
  }

  visit(outDir);
  if (emptyPages.length > 0) {
    throw new Error(
      `generated empty documentation pages:\n${emptyPages.map((page) => `- ${page}`).join("\n")}`,
    );
  }
}

/** Write a stub at each removed page's URL that sends readers to its new home. */
function writeRedirectStubs(outDir: string) {
  for (const [from, redirect] of Object.entries(pageRedirects)) {
    const file = join(outDir, stubFile(from));
    if (existsSync(file)) {
      throw new Error(`${from} is both a documentation page and a redirect`);
    }
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, redirectStub(redirect, siteUrl));
  }
}

// https://vitepress.dev/reference/site-config
/** Whether a file at this path is read as a mise config (mirrors `path_is_config` in the schema conformance test). */
function pathIsConfig(path: string): boolean {
  const name = path.split("/").pop()!;
  if (!name.endsWith(".toml")) return false;
  let stem = name.slice(0, -".toml".length);
  if (stem.startsWith(".")) stem = stem.slice(1);
  if (stem === "mise" || stem.startsWith("mise."))
    return stem !== "mise.plugin";
  const inConfigDir =
    path.includes("mise/") || path.includes("MISE_CONFIG_DIR");
  return (
    inConfigDir &&
    (stem === "config" ||
      stem.startsWith("config.") ||
      path.includes("conf.d/"))
  );
}

/**
 * Every ```` ```toml ```` or ```` ```mise-toml ```` block that shows a mise config (no title, a label, or a title naming a
 * mise config file) is shown in a mise.toml editor that knows the schema: hovering a key says
 * what it is. It is read-only unless the fence says ```` ```toml editor ````, which also lets the
 * reader try changes; `share` keeps the config in the URL. A `<!-- schema: skip -->` or
 * `<!-- schema: invalid -->` line above a block leaves it a plain code block, as the schema
 * conformance test treats it. A `plain` flag does the same.
 */
function miseTomlEditorFence(md: MarkdownIt) {
  const fence = md.renderer.rules.fence!;
  md.renderer.rules.fence = (tokens, idx, options, env, self) => {
    const info = tokens[idx].info.trim();
    const [lang, ...flags] = info.split(/\s+/);
    if (!["toml", "mise-toml"].includes(lang) || flags.includes("plain")) {
      return fence(tokens, idx, options, env, self);
    }
    const explicit = flags.includes("editor");
    const title = /\[([^\]]*)\]/.exec(info)?.[1];
    const isConfig =
      title === undefined || !/[./]/.test(title) || pathIsConfig(title);
    const above = tokens[idx - 1];
    const marked =
      above?.type === "html_block" &&
      /^\s*<!--\s*schema:\s*(skip|invalid)\b/.test(above.content);
    if (!explicit && (!isConfig || marked)) {
      return fence(tokens, idx, options, env, self);
    }
    const code = md.utils.escapeHtml(tokens[idx].content);
    const readonly = explicit && !flags.includes("readonly") ? "" : " readonly";
    const share = flags.includes("share") ? " share" : "";
    const compact = explicit ? "" : " compact";
    const label = title ? ` title="${md.utils.escapeHtml(title)}"` : "";
    // VitePress's code groups show and hide their blocks by this wrapper's `language-*` and
    // `active` classes, so a config inside a group keeps them.
    const active = flags.includes("active") ? " active" : "";
    return `<div class="language-toml${active}"><MiseTomlEditor code="${code}"${readonly}${share}${compact}${label} /></div>\n`;
  };
}

export default withMermaid(
  defineConfig({
    title: "mise-en-place",
    description: siteDescription,
    lang: "en-US",
    // The contributor guide in docs/README.md is for GitHub, not the site.
    // public/ holds Markdown that is served as it is (the mise.toml reference
    // written by reference-md.ts), not pages.
    srcExclude: ["README.md", "public/**"],
    lastUpdated: true,
    appearance: true,
    mermaid: {},
    sitemap: {
      hostname: "https://mise.jdx.dev",
    },
    themeConfig: {
      // https://vitepress.dev/reference/default-theme-config
      logo: { light: "/logo-light.svg", dark: "/logo-dark.svg" },
      outline: "deep",
      nav: [
        {
          text: "Dev tools",
          link: "/dev-tools/",
          activeMatch: "^/(dev-tools|lang|core-tools|registry)",
        },
        {
          text: "Environments",
          link: "/environments/",
          activeMatch: "^/(environments|shell-aliases|hooks|direnv)",
        },
        { text: "Tasks", link: "/tasks/", activeMatch: "^/(tasks|daemons)" },
        {
          text: "Bootstrap",
          link: "/bootstrap",
          activeMatch: "^/(bootstrap|dotfiles)",
        },
        {
          text: "Reference",
          items: [
            {
              items: [
                { text: "CLI commands", link: "/cli/" },
                { text: "mise.toml", link: "/configuration" },
                { text: "Settings", link: "/configuration/settings" },
                {
                  text: "MISE_* variables",
                  link: "/configuration/environment-variables",
                },
                {
                  text: "Task configuration",
                  link: "/tasks/task-configuration",
                },
                { text: "Tool registry", link: "/registry" },
              ],
            },
            {
              items: [
                { text: "Troubleshooting", link: "/troubleshooting" },
                { text: "Error messages", link: "/errors" },
                { text: "Glossary", link: "/glossary" },
              ],
            },
          ],
        },
        { text: "mise-versions", link: "https://mise-versions.jdx.dev/" },
        {
          text: `v${latestVersion}`,
          // The releases page opens the release named in the hash.
          link: `/releases#${latestVersion}`,
        },
      ],
      sidebar,

      socialLinks: [
        { icon: "github", link: "https://github.com/jdx/mise" },
        { icon: "discord", link: "https://discord.gg/mABnUDvP57" },
      ],

      editLink: {
        pattern: "https://github.com/jdx/mise/edit/main/docs/:path",
      },
      search: {
        provider: "algolia",
        options: {
          indexName: "rtx",
          appId: "1452G4RPSJ",
          apiKey: "ad09b96a7d2a30eddc2771800da7a1cf",
          insights: true,
        },
      },
      footer: false,
      carbonAds: {
        code: "CWYIPKQN",
        placement: "misejdxdev",
      },
    },
    markdown: {
      languages: [
        // Load base languages needed for embedded support
        "toml",
        "shell",
        "bash",
        // TODO: Once Shiki bundles KDL (tracked in shikijs/textmate-grammars-themes),
        // we can import it from 'shiki/langs/kdl' instead of storing locally
        {
          ...kdlGrammar,
          name: "kdl",
          scopeName: "source.kdl",
        } as any,
        // Custom mise.toml grammar with embedded KDL (usage fields) and bash (run fields)
        {
          ...miseTomlGrammar,
          name: "mise-toml",
          aliases: ["mise.toml"],
          scopeName: "source.mise-toml",
        } as any,
      ],
      config(md) {
        md.use(groupIconMdPlugin);
        md.use(tabsMarkdownPlugin);
        md.use(miseTomlEditorFence);
      },
    },
    vite: {
      build: {
        target: esbuildTarget,
      },
      // The dev server pre-bundles dependencies with its own target, which
      // does not follow build.target.
      optimizeDeps: {
        esbuildOptions: { target: esbuildTarget },
        // withMermaid includes mermaid's CommonJS dependencies by bare name,
        // which do not resolve from here in an isolated node_modules. Unbundled,
        // they have no default export and every page fails to load.
        include: ["vitepress-plugin-mermaid > mermaid"],
      },
      plugins: [
        ...releaseNotesPlugin({ root: resolve(configDir, "../..") }),
        {
          name: "mise-schema-assets",
          apply: "build",
          buildStart() {
            for (const filename of publicSchemas) {
              this.emitFile({
                type: "asset",
                fileName: `schema/${filename}`,
                source: readFileSync(
                  resolve(configDir, "../../schema", filename),
                ),
              });
            }
          },
        },
        groupIconVitePlugin({
          customIcon: {
            ".toml": "vscode-icons:file-type-toml",
            brew: "logos:homebrew",
            python: "logos:python",
            node: "logos:nodejs",
            ruby: "logos:ruby",
          },
        }),
      ],
    },
    head: [
      // Favicon
      ["link", { rel: "icon", href: "/favicon.ico", sizes: "any" }],
      [
        "link",
        {
          rel: "icon",
          href: "/favicon-16x16.png",
          type: "image/png",
          sizes: "16x16",
        },
      ],
      [
        "link",
        {
          rel: "icon",
          href: "/favicon-32x32.png",
          type: "image/png",
          sizes: "32x32",
        },
      ],
      ["link", { rel: "icon", href: "/favicon.svg", type: "image/svg+xml" }],
      ["link", { rel: "manifest", href: "/site.webmanifest" }],
      ["meta", { name: "theme-color", content: brandColor }],
      // Pre-paint setup to avoid first-load pop-in (see custom.css "preboot"
      // rules; Layout.vue removes the preboot classes right after hydration):
      // - `preboot` disables navbar transitions so hydration state
      //   corrections snap instead of visibly fading
      // - other pages: pre-apply the has-sidebar navbar layout so the
      //   search/menu don't jump right when hydration adds the class
      // - reserve the announcement banner's space from the cached height so
      //   the header doesn't jump when the banner arrives (banner.ts)
      [
        "script",
        {},
        `(function () {
  try {
    var d = document.documentElement;
    var p = location.pathname;
    d.classList.add("preboot");
    if (p !== "/" && p !== "/index.html") {
      d.classList.add("preboot-sidebar");
    }
    var c = JSON.parse(localStorage.getItem("jdx-banner-cache") || "null");
    var expires = c && c.expires ? Date.parse(c.expires) : NaN;
    var now = Date.now();
    var metadataValid =
      c &&
      typeof c.id === "string" &&
      typeof c.height === "string" &&
      /^[1-9]\\d*(?:\\.\\d+)?px$/.test(c.height) &&
      Number.isFinite(c.width) &&
      typeof c.fontSize === "string" &&
      Number.isFinite(c.pixelRatio) &&
      Number.isFinite(c.cachedAt) &&
      c.cachedAt <= now &&
      now - c.cachedAt < 300000 &&
      (!c.expires || (typeof c.expires === "string" && Number.isFinite(expires) && now < expires));
    var contextMatches =
      metadataValid &&
      c.width === innerWidth &&
      c.fontSize === getComputedStyle(d).fontSize &&
      c.pixelRatio === devicePixelRatio;
    if (contextMatches && localStorage.getItem("jdx-banner-dismissed") !== c.id)
      d.style.setProperty("--vp-layout-top-height", c.height);
    else if (c && !metadataValid)
      localStorage.removeItem("jdx-banner-cache");
  } catch (e) {}
})();`,
      ],
      [
        "link",
        {
          rel: "apple-touch-icon",
          href: "/apple-touch-icon.png",
          sizes: "180x180",
        },
      ],
      // Body text on every page; the other self-hosted faces load when used.
      [
        "link",
        {
          rel: "preload",
          href: "/fonts/dmsans-latin.woff2",
          as: "font",
          type: "font/woff2",
          crossorigin: "",
        },
      ],
      // Google Fonts (Cormorant Garamond only; see custom.css for why the
      // others are self-hosted)
      [
        "link",
        {
          rel: "preconnect",
          href: "https://fonts.googleapis.com",
        },
      ],
      [
        "link",
        {
          rel: "preconnect",
          href: "https://fonts.gstatic.com",
          crossorigin: "",
        },
      ],
      [
        "link",
        {
          href: "https://fonts.googleapis.com/css2?family=Cormorant+Garamond:ital,wght@0,300;0,400;0,500;0,600;0,700;1,300;1,400&display=swap",
          rel: "stylesheet",
        },
      ],
      [
        "script",
        {
          async: "",
          src: "https://www.googletagmanager.com/gtag/js?id=G-B69G389C8T",
        },
      ],
      [
        "script",
        {},
        `window.dataLayer = window.dataLayer || [];
      function gtag(){dataLayer.push(arguments);}
      gtag('js', new Date());
      gtag('config', 'G-B69G389C8T');`,
      ],
      // Open Graph
      ["meta", { property: "og:site_name", content: "mise-en-place" }],
      // og:type is set per page in transformHead: with a rendered showreel,
      // the homepage is a video.other.
      ["meta", { property: "og:locale", content: "en_US" }],
      ["meta", { property: "og:image:width", content: "1200" }],
      ["meta", { property: "og:image:height", content: "630" }],
      ["meta", { property: "og:image:type", content: "image/png" }],
      ["meta", { name: "twitter:card", content: "summary_large_image" }],
      ["meta", { name: "twitter:site", content: "@jdxcode" }],
    ],
    transformHead({ pageData, title, description, siteConfig }) {
      const heading =
        pageData.relativePath === "index.md"
          ? "Dev tools, env vars, and tasks in one CLI"
          : pageData.title || "mise";
      const card = socialCard(
        heading,
        pageData.frontmatter.socialDescription || description,
      );
      writeSocialCard(siteConfig.outDir, card);
      const image = new URL(card.path, `${siteUrl}/`).toString();
      const imageAlt = `${heading} — mise docs. ${card.subtitle}`;
      const url = pageUrl(pageData.relativePath);
      const video: HeadTag[] =
        pageData.relativePath === "index.md" ? showreelVideoTags() : [];

      return [
        ...(pageData.relativePath === "404.md"
          ? [["meta", { name: "robots", content: "noindex" }] as HeadTag]
          : []),
        [
          "meta",
          {
            property: "og:type",
            content: video.length ? "video.other" : "website",
          },
        ],
        ...video,
        ["meta", { property: "og:url", content: url }],
        ["meta", { property: "og:image", content: image }],
        ["meta", { property: "og:image:alt", content: imageAlt }],
        ["meta", { name: "twitter:image", content: image }],
        ["meta", { name: "twitter:image:alt", content: imageAlt }],
        ["meta", { property: "og:title", content: title }],
        ["meta", { property: "og:description", content: description }],
        ["meta", { name: "twitter:title", content: title }],
        ["meta", { name: "twitter:description", content: description }],
        [
          "script",
          { type: "application/ld+json" },
          ldJson({
            "@context": "https://schema.org",
            "@type": "WebPage",
            name: title,
            description,
            url,
            isPartOf: {
              "@type": "WebSite",
              name: "mise-en-place",
              url: siteUrl,
            },
          }),
        ],
      ];
    },
    transformPageData(pageData) {
      const description = pageDescription(
        pageData.frontmatter,
        pageData.relativePath,
      );
      pageData.description = description;
      pageData.frontmatter.description = description;
      const canonicalUrl = pageUrl(pageData.relativePath);

      pageData.frontmatter.head ??= [];
      pageData.frontmatter.head.push([
        "link",
        { rel: "canonical", href: canonicalUrl },
      ]);
      pageData.frontmatter.head.push([
        "link",
        {
          rel: "sitemap",
          href: "https://mise.jdx.dev/sitemap.xml",
          type: "application/xml",
          title: "Sitemap",
        },
      ]);
      // The page as Markdown, which crates/mise-agent-docs writes next to it.
      // The home page has none: it is a layout, not text.
      if (!["index.md", "404.md"].includes(pageData.relativePath)) {
        pageData.frontmatter.head.push([
          "link",
          {
            rel: "alternate",
            type: "text/markdown",
            href: `/${pageData.relativePath}`,
          },
        ]);
      }
    },
    transformHtml(code) {
      return code.replace(
        /<script id="check-dark-mode">/,
        '<script id="check-dark-mode" data-cfasync="false">',
      );
    },
    buildEnd(siteConfig) {
      assertNoEmptyDocPages(siteConfig.outDir);
      writeRedirectStubs(siteConfig.outDir);
    },
  }),
);
