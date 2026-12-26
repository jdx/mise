import type { EnhanceAppContext, Theme } from "vitepress";
import { contextualSidebars } from "../navigation";
import DefaultTheme from "vitepress/theme";
import { enhanceAppWithTabs } from "vitepress-plugin-tabs/client";
import { initBanner } from "./banner";
import { rankedSearchClient } from "./search.mjs";
import "virtual:group-icons.css";
import "./custom.css";
import "./landing.css";
import Layout from "./Layout.vue";
import MiseTomlEditor from "../../components/mise-toml-editor.vue";
import { nextTick, onMounted, onUnmounted } from "vue";
import { anchorRedirectTarget } from "../redirects.mjs";
import { data as starsData } from "../stars.data";

// A link to a section that moved to another page lands on the old page with a
// hash that matches nothing there; send the reader to the section's new home.
async function followMovedSection() {
  const { pathname, hash } = window.location;
  if (!hash) return;
  let id = hash.slice(1);
  try {
    id = decodeURIComponent(id);
  } catch {
    // Keep the raw id.
  }
  if (document.getElementById(id)) return;
  const { anchorRedirects } = await import("../anchor-redirects.mjs");
  // The reader may have navigated while the map loaded.
  if (window.location.pathname !== pathname || window.location.hash !== hash) {
    return;
  }
  const target = anchorRedirectTarget(pathname, hash, anchorRedirects);
  if (target) window.location.replace(target);
}

// DocSearch takes the function that wraps its client as an option, and the site
// data that carries the other options is JSON, so it is added here.
function rankSearchResults(siteData: EnhanceAppContext["siteData"]) {
  const { themeConfig } = siteData.value;
  const { search } = themeConfig;
  if (search?.provider !== "algolia") return;
  const options = {
    ...search.options,
    transformSearchClient: rankedSearchClient,
  };
  siteData.value = {
    ...siteData.value,
    themeConfig: { ...themeConfig, search: { ...search, options } },
  };
}

export default {
  extends: DefaultTheme,
  Layout,
  enhanceApp({ app, router, siteData }) {
    enhanceAppWithTabs(app);
    rankSearchResults(siteData);
    const { themeConfig } = siteData.value;
    // The SSR renderer reuses site data across pages.
    if (Array.isArray(themeConfig.sidebar)) {
      siteData.value = {
        ...siteData.value,
        themeConfig: {
          ...themeConfig,
          sidebar: contextualSidebars(themeConfig.sidebar),
        },
      };
    }
    app.component("MiseTomlEditor", MiseTomlEditor);
    initBanner();

    const onBeforeRouteChange = router.onBeforeRouteChange;
    router.onBeforeRouteChange = async (to) => {
      if (typeof window !== "undefined") {
        const url = new URL(to, window.location.origin);
        if (
          url.origin === window.location.origin &&
          url.pathname.startsWith("/tools/")
        ) {
          const toolPath = url.pathname.replace(/\.html$/, "");
          window.location.assign(
            `https://mise-versions.jdx.dev${toolPath}${url.search}${url.hash}`,
          );
          return false;
        }
      }
      return onBeforeRouteChange?.(to);
    };

    const onAfterRouteChange = router.onAfterRouteChange;
    router.onAfterRouteChange = async (to) => {
      await onAfterRouteChange?.(to);
      if (typeof window === "undefined") return;
      await nextTick();
      await followMovedSection();
    };
  },
  setup() {
    let observer: MutationObserver | undefined;
    onMounted(() => {
      void followMovedSection();

      // The nav bar renders the GitHub link twice: inline, and inside the "..."
      // overflow menu that replaces it below 1280px. Both need their own badge.
      const addStarCount = () => {
        if (!starsData.stars) return false;

        const githubLinks = document.querySelectorAll(
          '.VPSocialLinks a[href*="github.com/jdx/mise"]',
        );
        githubLinks.forEach((githubLink) => {
          if (githubLink.querySelector(".star-count")) return;
          const starBadge = document.createElement("span");
          starBadge.className = "star-count";
          starBadge.title = "GitHub Stars";
          const glyph = document.createElement("span");
          glyph.className = "star-glyph";
          glyph.textContent = "★";
          glyph.setAttribute("aria-hidden", "true");
          starBadge.append(glyph, starsData.stars);
          githubLink.appendChild(starBadge);
        });
        return (
          githubLinks.length > 0 &&
          Array.from(githubLinks).every((link) =>
            link.querySelector(".star-count"),
          )
        );
      };

      if (addStarCount()) return;

      // The nav mounts after the theme, so wait for it rather than re-running on
      // every mutation the page makes for the rest of its life.
      observer = new MutationObserver(() => {
        if (addStarCount()) observer?.disconnect();
      });
      observer.observe(document.querySelector(".VPNav") || document.body, {
        childList: true,
        subtree: true,
      });
    });
    onUnmounted(() => observer?.disconnect());
  },
} satisfies Theme;
