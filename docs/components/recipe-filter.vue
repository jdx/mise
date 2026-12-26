<script setup lang="ts">
import { ref } from "vue";
const label = ref<HTMLLabelElement>();
const count = ref<number>();
// The Markdown table is the index for browsers without JS and for the CLI.
function filter(event: Event) {
  const words = (event.target as HTMLInputElement).value
    .toLowerCase()
    .trim()
    .split(/\s+/);
  const rows = label.value!.nextElementSibling!.querySelectorAll("tbody tr");
  let matches = 0;
  for (const row of rows) {
    const text = row.textContent.toLowerCase();
    row.toggleAttribute("hidden", !words.every((word) => text.includes(word)));
    if (!row.hasAttribute("hidden")) matches++;
  }
  count.value = matches;
}
</script>
<template>
  <label ref="label"
    >Find a recipe
    <input
      type="search"
      placeholder="Try Python, Redis or CI"
      @input="filter"
    />
    <span aria-live="polite" v-if="count !== undefined"
      >{{ count }} {{ count === 1 ? "match" : "matches" }}</span
    >
  </label>
</template>
<style scoped>
label {
  display: flex;
  gap: 12px;
  align-items: center;
  flex-wrap: wrap;
  font-size: 14px;
  font-weight: 600;
}
input {
  border-radius: 8px;
  border: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
  padding: 8px 12px;
  flex: 1;
  min-width: 10em;
}
</style>
