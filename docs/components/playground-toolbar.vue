<script setup lang="ts">
import { computed } from "vue";
import { playgroundExamples } from "./project-preview";
const props = defineProps<{
  text: string;
  original: string;
  shared?: string;
  sample: string;
  copied: string;
}>();
const emit = defineEmits<{
  replace: [text: string, name: string];
  reset: [text: string];
  copy: [];
  share: [];
}>();
const samples = computed(
  () =>
    new Map<string, string>([
      ["Build pipeline", props.original],
      ...Object.entries(playgroundExamples),
      ...(props.shared !== undefined
        ? [["Shared config", props.shared] as [string, string]]
        : []),
    ]),
);
function choose(name: string) {
  emit("replace", samples.value.get(name)!, name);
}
</script>
<template>
  <div class="play-tools">
    <label
      >Example
      <select
        :value="sample"
        @change="choose(($event.target as HTMLSelectElement).value)"
      >
        <option v-for="name in samples.keys()" :key="name">{{ name }}</option>
      </select>
    </label>
    <div class="play-actions">
      <button
        type="button"
        @click="emit('reset', samples.get(sample)!)"
        title="Restore the current example"
      >
        <svg viewBox="0 0 24 24"><path d="M4 10a8 8 0 1 1 2 8M4 4v6h6" /></svg
        >Reset
      </button>
      <button type="button" @click="emit('copy')">
        <svg viewBox="0 0 24 24">
          <rect x="8" y="8" width="13" height="13" rx="2" />
          <path d="M15 5V3H3v12h2" /></svg
        >{{ copied === "config" ? "Copied" : "Copy" }}
      </button>
      <button
        type="button"
        @click="emit('share')"
        title="The URL will include your config. Leave out secrets."
      >
        <svg viewBox="0 0 24 24">
          <path
            d="M10 13a5 5 0 0 1 0-7l2-2a5 5 0 0 1 7 7l-2 2M14 11a5 5 0 0 1 0 7l-2 2a5 5 0 0 1-7-7l2-2"
          /></svg
        >{{ copied === "link" ? "Link copied" : "Copy link" }}
      </button>
      <a
        :href="'data:text/plain;charset=utf-8,' + encodeURIComponent(text)"
        download="mise.toml"
        ><svg viewBox="0 0 24 24">
          <path d="M12 3v12m-5-5 5 5 5-5M4 16v5h16v-5" /></svg
        >Download</a
      >
    </div>
    <span v-if="copied === 'config-failed'" role="status"
      >Copy failed. Select and copy the text in the editor.</span
    >
    <span v-else-if="copied === 'link-failed'" role="status"
      >Copy failed. Copy the link from your address bar.</span
    >
  </div>
</template>
<style scoped>
.play-tools,
.play-actions,
label,
button,
.play-actions a {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.play-tools {
  grid-column: 1/-1;
  justify-content: space-between;
  font-size: 14px;
  font-weight: 600;
}
label {
  color: var(--vp-c-text-2);
}
select,
button,
.play-actions a {
  background: var(--vp-c-bg);
  border: 1px solid var(--vp-c-border);
  border-radius: 9px;
  color: var(--vp-c-text-1);
  padding: 6px 12px;
  min-height: 38px;
}
select {
  appearance: auto;
  cursor: pointer;
}
button:hover,
select:hover {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}
.play-actions a {
  background: var(--vp-button-brand-bg);
  border-color: transparent;
  color: var(--vp-button-brand-text);
  font-weight: 600;
  text-decoration: none;
}
.play-actions a:hover {
  background: var(--vp-button-brand-hover-bg);
  color: var(--vp-button-brand-text);
}
svg {
  width: 16px;
  height: 16px;
  fill: none;
  stroke: currentColor;
  stroke-linejoin: round;
  stroke-linecap: round;
  stroke-width: 1.8;
}
@media (max-width: 720px) {
  label,
  .play-actions {
    width: 100%;
  }
  select {
    flex: 1;
  }
  .play-actions {
    gap: 5px;
  }
  button,
  .play-actions a {
    justify-content: center;
    padding: 5px 7px;
    font-size: 13px;
    flex: 1 0 auto;
  }
}
@media (max-width: 490px) {
  svg {
    display: none;
  }
}
</style>
