<template>
  <DefaultTheme.Layout
    :class="{ 'learn-index': page.relativePath === 'learn/index.md' }"
  >
    <template #home-hero-info><span /></template>
    <template #home-hero-before><HomeHero /></template>
    <!-- Under the hero; left out of builds without a render. -->
    <template #home-hero-after><HomeShowreel /></template>
    <template #doc-before>
      <nav v-if="trail" class="doc-trail" aria-label="Breadcrumb">
        <a :href="trail.link">{{ trail.section }}</a>
        <template v-if="trail.group">
          <span aria-hidden="true">/</span>{{ trail.group }}
        </template>
      </nav>
      <a
        v-if="section"
        class="config-link"
        :href="'/configuration/reference.html#' + section"
      >
        mise.toml · {{ section }} →
      </a>
      <a v-if="video" class="config-link" :href="video.url"
        >▶ Watch {{ video.label }} in the video tour</a
      >
      <CourseProgress
        v-if="page.relativePath.startsWith('learn/')"
        :page="page.relativePath"
      />
    </template>
    <template #layout-bottom>
      <EndevSponsors />
      <EndevFooter />
    </template>
  </DefaultTheme.Layout>
</template>

<script setup lang="ts">
import DefaultTheme from "vitepress/theme";
import { contains } from "../navigation";
import type { SidebarItem } from "../sidebar";
import { useData } from "vitepress";
import { sectionFor } from "../../components/related-commands";
import { computed, defineAsyncComponent, onMounted } from "vue";
import EndevFooter from "./EndevFooter.vue";
import EndevSponsors from "./EndevSponsors.vue";
import HomeHero from "./HomeHero.vue";
import { data as showreel } from "../showreel.data";
import { guides, chapterUrl } from "./tour";
import HomeShowreel from "./HomeShowreel.vue";

const { page, theme } = useData();
const video = computed(() => {
  const entry = Object.entries(guides).find(
    ([, guide]) => guide.page === page.value.relativePath,
  );
  if (!entry) return;
  const [id, guide] = entry;
  const chapter = showreel?.chapters.find((c) => c.id === id);
  return {
    label: chapter?.label ?? guide.title,
    url: (chapter ? "" : "https://mise.jdx.dev") + chapterUrl(id),
  };
});
const trail = computed(() => {
  const path = "/" + page.value.relativePath;
  const groups: SidebarItem[] | undefined = theme.value.sidebar?.[path];
  const first = groups?.[0];
  const link = first?.items?.[0]?.link;
  const route = path.replace(/index\.md$/, "").replace(/\.md$/, "");
  if (!first || !link || route === link) return;
  const group = groups?.find((item) => contains(item, route));
  if (!group || group.text === "Build a project") return;
  return {
    link: link.endsWith("/") ? link : link + ".html",
    section: first.text,
    group: group === first ? "" : group.text,
  };
});
const section = computed(() => sectionFor(page.value.relativePath));
const CourseProgress = defineAsyncComponent(
  () => import("./CourseProgress.vue"),
);

onMounted(() => {
  // Drop the pre-paint sidebar layout after hydration has painted.
  requestAnimationFrame(() =>
    requestAnimationFrame(() =>
      document.documentElement.classList.remove("preboot", "preboot-sidebar"),
    ),
  );
});
</script>

<style scoped>
.doc-trail {
  display: flex;
  align-items: center;
  gap: 12px;
  margin-bottom: 18px;
  font: 500 12px/1.6 var(--vp-font-family-mono);
  color: var(--vp-c-text-2);
  text-transform: uppercase;
  letter-spacing: 0.07em;
}
.doc-trail a {
  color: var(--vp-c-brand-1);
}
.doc-trail a:hover {
  text-decoration: underline;
}
.doc-trail span {
  color: var(--vp-c-text-3);
}
.config-link {
  display: inline-block;
  font: 500 14px var(--vp-font-family-mono);
  color: var(--vp-c-brand-1);
  margin-bottom: 16px;
}
.config-link:hover {
  text-decoration: underline;
}
</style>
