<script setup lang="ts">
import TomlTokens from "../../components/toml-tokens.vue";
import { computed, ref, watch } from "vue";
import { data } from "../course.data";
const props = defineProps<{ page: string }>();
const index = computed(() =>
  data.findIndex((chapter) => chapter.page === props.page),
);
const chapter = computed(() => data[index.value]);
const selected = ref("mise.toml");
watch(index, () => {
  selected.value = "mise.toml";
});
</script>
<template>
  <section v-if="chapter" :key="page" class="course">
    <div class="track">
      <a href="/learn/">Build a project</a>
      <span>Chapter {{ index + 1 }} of {{ data.length }}</span>
    </div>
    <div class="steps">
      <a
        v-for="(item, i) in data"
        :key="item.page"
        :href="'/' + item.page.replace(/\.md$/, '.html')"
        :aria-label="'Chapter ' + (i + 1)"
        :aria-current="i === index ? 'step' : undefined"
        :class="{ filled: i <= index }"
      ></a>
    </div>
    <a
      class="download"
      :href="chapter.zip"
      :download="`hello-chapter-${index + 1}.zip`"
      >↓ Download chapter {{ index + 1 }} (.zip)</a
    >
    <details v-if="index > 0">
      <summary>Hello files after this chapter</summary>
      <p v-if="index >= 6">
        Generate mise.lock locally with the steps in
        <a href="/learn/lock.html">chapter 7</a>.
      </p>
      <p v-if="index === 8">
        The ZIP keeps machine/mise.toml outside the hello/ repository.
      </p>
      <label
        >File
        <select v-model="selected">
          <option v-for="(_, name) in chapter.files" :key="name">
            {{ name }}
          </option>
        </select>
      </label>
      <pre><code><TomlTokens v-if="selected.endsWith('.toml')" :code="chapter.files[selected]" /><template v-else>{{ chapter.files[selected] }}</template></code></pre>
      <a
        :download="selected.split('/').pop()"
        :href="
          'data:text/plain;charset=utf-8,' +
          encodeURIComponent(chapter.files[selected])
        "
        >Download {{ selected }}</a
      >
    </details>
  </section>
</template>
<style scoped>
.course {
  margin-bottom: 24px;
  font-size: 14px;
  color: var(--vp-c-text-2);
}
.track,
.steps {
  display: flex;
  justify-content: space-between;
  gap: 6px;
}
.steps a {
  flex: 1;
  padding: 10px 0;
}
.steps a::before {
  display: block;
  content: "";
  height: 4px;
  border-radius: 3px;
  background: var(--vp-c-divider);
}
.steps .filled::before,
.steps a:hover::before {
  background: var(--vp-c-brand-1);
}
a,
summary {
  font-weight: 600;
  color: var(--vp-c-brand-1);
  cursor: pointer;
}
.download {
  display: inline-block;
  margin: 0 0 10px;
}
details {
  background: var(--vp-c-bg-soft);
  border-radius: 10px;
  padding: 10px 14px;
}
select {
  appearance: auto;
  max-width: 100%;
  background: var(--vp-c-bg);
  color: inherit;
  padding: 6px;
  margin: 10px 0;
  border-radius: 6px;
}
pre {
  padding: 12px;
  background: var(--vp-c-bg);
  overflow-x: auto;
  margin-bottom: 8px;
}
</style>
