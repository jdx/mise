<script setup lang="ts">
import { data } from "../.vitepress/starters.data";
import { playgroundUrl } from "./playground-url";
defineProps<{ name: string }>();
</script>
<template>
  <div class="starter">
    <a :download="'mise-' + name + '.zip'" :href="data[name].zip"
      >↓ Download {{ name }}.zip</a
    >
    <a v-if="name !== 'monorepo'" :href="playgroundUrl(data[name].config)"
      >Edit mise.toml in the playground →</a
    >
  </div>
</template>
<style scoped>
.starter {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 12px 20px;
  margin: 16px 0;
  font-size: 14px;
}
.starter a[download] {
  background: var(--vp-button-brand-bg);
  color: var(--vp-button-brand-text);
  border-radius: 9px;
  padding: 8px 14px;
  font-weight: 650;
  text-decoration: none;
}
.starter a[download]:hover {
  background: var(--vp-button-brand-hover-bg);
}
</style>
