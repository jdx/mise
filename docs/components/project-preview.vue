<script setup lang="ts">
import { computed, ref } from "vue";
import { graph, preview } from "./project-preview";
const props = defineProps<{ text: string }>();
const selected = ref("");
const project = computed(() => {
  try {
    return preview(props.text);
  } catch {
    return null;
  }
});
const target = computed(() => {
  const tasks = project.value?.tasks;
  return tasks?.has(selected.value)
    ? selected.value
    : tasks?.keys().next().value;
});
const plan = computed(() => {
  if (!project.value || target.value === undefined) return null;
  try {
    return graph(project.value.tasks, target.value);
  } catch (error) {
    return { error: String(error) };
  }
});
</script>
<template>
  <section class="preview" aria-label="Project preview">
    <strong>Project preview</strong>
    <template v-if="project">
      <dl>
        <dt>mise install · requests</dt>
        <dd>{{ project.tools.join(", ") || "No tools" }}</dd>
        <dt>mise env · literal values</dt>
        <dd>{{ project.variables.join(", ") || "No simple variables" }}</dd>
      </dl>
      <template v-if="plan">
        <label
          >mise run
          <select
            :value="target"
            @change="selected = ($event.target as HTMLSelectElement).value"
          >
            <option v-for="name in project.tasks.keys()" :key="name">
              {{ name }}
            </option>
          </select>
        </label>
        <div aria-live="polite">
          <p v-if="'error' in plan">{{ plan.error }}</p>
          <div v-else class="graph">
            <div v-for="(level, i) in plan.levels" :key="i">
              <div v-for="task in level" :key="task" class="node">
                <b>{{ task }}</b>
                <small v-if="plan.edges.get(task)?.length"
                  >After {{ plan.edges.get(task)?.join(", ") }}</small
                >
              </div>
            </div>
          </div>
        </div>
      </template>
      <p v-else>No local tasks</p>
    </template>
    <p v-else>Complete the TOML to see the preview.</p>
  </section>
</template>
<style scoped>
.preview {
  border: 1px solid var(--vp-c-divider);
  border-radius: 10px;
  padding: 16px;
  margin: 16px 0;
  font-size: 14px;
  overflow-wrap: anywhere;
}
dt,
label {
  font-family: var(--vp-font-family-mono);
  font-weight: 600;
}
dt {
  margin-top: 10px;
}
dd {
  margin: 0 0 12px;
}
select {
  appearance: auto;
  background: var(--vp-c-bg-soft);
  color: inherit;
  padding: 6px;
  border-radius: 6px;
  max-width: 100%;
}
.graph {
  display: flex;
  align-items: center;
  gap: 20px;
  margin-top: 12px;
  overflow: auto;
}
.graph > div {
  position: relative;
  min-width: 108px;
  flex: 1;
}
.graph > div + div::before {
  content: "→";
  position: absolute;
  top: calc(50% - 12px);
  left: -17px;
}
.node {
  padding: 8px;
  background: var(--vp-c-brand-soft);
  border-radius: 8px;
  text-align: center;
  margin: 4px 0;
}
small {
  display: block;
  font-size: 12px;
}
</style>
