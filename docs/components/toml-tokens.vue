<script setup lang="ts">
import { computed } from "vue";
import { tokens } from "../.vitepress/mise-toml/highlight";
const props = defineProps<{ code: string }>();
const parts = computed(() => tokens(props.code));
</script>

<template>
  <span class="toml-tokens"
    ><template v-for="(part, i) in parts" :key="i"
      ><span v-if="part.kind" :class="part.kind">{{ part.text }}</span
      ><template v-else>{{ part.text }}</template></template
    ></span
  >
</template>

<style>
.toml-tokens,
.mise-toml-editor {
  --mte-heading: var(--vp-c-brand-1);
  --mte-key: var(--vp-c-indigo-1);
  --mte-string: var(--vp-c-green-1);
  --mte-literal: var(--vp-c-yellow-1);
  --mte-comment: var(--vp-c-text-3);
  --mte-punctuation: var(--vp-c-text-2);
}
.toml-tokens .heading {
  color: var(--mte-heading);
  font-weight: 600;
}
.toml-tokens .propertyName {
  color: var(--mte-key);
}
.toml-tokens .string {
  color: var(--mte-string);
}
.toml-tokens :is(.bool, .atom, .number) {
  color: var(--mte-literal);
}
.toml-tokens .comment {
  color: var(--mte-comment);
  font-style: italic;
}
.toml-tokens :is(.punctuation, .operator, .bracket) {
  color: var(--mte-punctuation);
}
</style>
