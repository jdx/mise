<template>
  <DefaultTheme.Layout
    :class="{ 'learn-index': page.relativePath === 'learn/index.md' }"
  >
    <template #home-hero-info><span /></template>
    <template #home-hero-before><HomeHero /></template>
    <!-- Under the hero; left out of builds without a render. -->
    <template #home-hero-after><HomeShowreel /></template>
    <template #doc-before>
      <a
        v-if="section"
        class="config-link"
        :href="'/configuration/reference.html#' + section"
      >
        mise.toml · {{ section }} →
      </a>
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
import { useData } from "vitepress";
import { sectionFor } from "../../components/related-commands";
import { computed, defineAsyncComponent, onMounted } from "vue";
import EndevFooter from "./EndevFooter.vue";
import EndevSponsors from "./EndevSponsors.vue";
import HomeHero from "./HomeHero.vue";
import HomeShowreel from "./HomeShowreel.vue";

const { page } = useData();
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
