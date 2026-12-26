<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { graph, preview, taskCommands } from "./project-preview";
const props = defineProps<{ text: string }>();
defineEmits<{ back: [] }>();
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
    return { error: error instanceof Error ? error.message : String(error) };
  }
});
const inspected = ref<string>();
watch(target, () => {
  inspected.value = undefined;
});
const focused = computed(() => {
  const current = plan.value;
  if (!current || "error" in current) return;
  return inspected.value && current.edges.has(inspected.value)
    ? inspected.value
    : target.value;
});
const commands = computed(() =>
  taskCommands(project.value?.tasks.get(focused.value ?? "")),
);
</script>
<template>
  <section class="preview" aria-label="Project preview">
    <div class="pane-heading">
      <strong>Project preview</strong>
      <button class="jump" type="button" @click="$emit('back')">
        ↑ Editor
      </button>
      <span class="live">Live</span>
    </div>
    <template v-if="project">
      <div class="group">
        <div class="label">Tools <span>{{ project.tools.length }}</span></div>
        <div v-if="project.tools.length" class="chips">
          <span v-for="tool in project.tools" :key="tool">{{ tool }}</span>
        </div>
        <p v-else>
          Add a tool under <code>[tools]</code> to see its version request.
        </p>
      </div>
      <div class="group">
        <div class="label">
          Environment <span>{{ project.variables.length }}</span>
        </div>
        <div v-if="project.variables.length" class="env">
          <div v-for="variable in project.variables" :key="variable">
            {{ variable.slice(0, variable.indexOf("="))
            }}<span> = {{ variable.slice(variable.indexOf("=") + 1) }}</span>
          </div>
        </div>
        <p v-else>No literal variables in <code>[env]</code>.</p>
      </div>
      <div class="group">
        <div class="label">Tasks <span>{{ project.tasks.size }}</span></div>
        <template v-if="plan">
          <label
            ><span aria-hidden="true">$</span> mise run
            <select
              aria-label="Task to preview"
              :value="target"
              @change="selected = ($event.target as HTMLSelectElement).value"
            >
              <option
                v-for="name in project.tasks.keys()"
                :key="name"
                :value="name"
              >
                {{ name }}
              </option>
            </select>
          </label>
          <div aria-live="polite">
            <p v-if="'error' in plan" class="warning">{{ plan.error }}</p>
            <template v-else>
              <div class="graph" aria-label="Task dependencies">
                <div v-for="(level, i) in plan.levels" :key="i" class="level">
                  <button
                    v-for="task in level"
                    :key="task"
                    type="button"
                    class="node"
                    :aria-pressed="focused === task"
                    @click="inspected = task"
                  >
                    {{ task }}
                  </button>
                </div>
              </div>
              <div class="commands">
                <b>{{ focused }}</b>
                <span v-if="focused && plan.edges.get(focused)?.length">
                  after {{ plan.edges.get(focused)?.join(", ") }}</span
                >
                <p v-if="commands.file">
                  Script file <code>{{ commands.file }}</code>
                </p>
                <template
                  v-for="(steps, label) in {
                    run: commands.run,
                    run_windows: commands.windows,
                  }"
                  :key="label"
                >
                  <template v-if="steps?.length">
                    <p v-if="commands.windows !== undefined">
                      {{ label === "run" ? "Default" : "Windows" }}
                    </p>
                    <template v-for="(command, i) in steps" :key="i">
                      <div v-if="command !== null" class="command">
                        {{ command }}
                      </div>
                      <p v-else>See the editor for this structured step.</p>
                    </template>
                  </template>
                </template>
                <p v-if="commands.windows?.length === 0">Skipped on Windows.</p>
                <p
                  v-if="
                    !commands.run.length &&
                    commands.windows === undefined &&
                    !commands.file
                  "
                >
                  No inline commands.
                </p>
              </div>
              <p v-if="plan.edges.size > 1">
                Select a task in the graph to inspect its commands.
              </p>
              <p v-else>This task has no local prerequisites.</p>
            </template>
          </div>
        </template>
        <p v-else>
          Define a task under <code>[tasks]</code> to see its dependencies.
        </p>
      </div>
    </template>
    <p v-else class="group">Finish the TOML to see the updated preview.</p>
  </section>
</template>
<style scoped>
.preview {
  font-size: 14px;
  overflow-wrap: anywhere;
  line-height: 1.55;
  color: var(--vp-c-text-1);
}
.group {
  padding: 17px 22px;
  border-top: 1px solid var(--vp-c-divider);
}
.live {
  display: flex;
  align-items: center;
  gap: 6px;
  color: var(--vp-c-green-1);
  font-size: 13px;
  font-weight: 600;
}
.live:before {
  content: "";
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: currentColor;
}
.label {
  display: flex;
  align-items: center;
  gap: 9px;
  margin-bottom: 10px;
  font-weight: 650;
  font-size: 15px;
}
.label span {
  font: 12px/20px var(--vp-font-family-mono);
  color: var(--vp-c-text-2);
  background: var(--vp-c-default-soft);
  padding: 0 6px;
  border-radius: 6px;
}
.chips {
  display: flex;
  gap: 6px;
  flex-wrap: wrap;
}
.chips span,
.env,
.command,
.graph,
label,
.commands b {
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
}
.chips span {
  background: var(--vp-c-indigo-soft);
  color: var(--vp-c-indigo-1);
  padding: 4px 8px;
  border-radius: 6px;
  font-weight: 550;
}
.env span {
  color: var(--vp-c-green-1);
}
label {
  display: flex;
  align-items: center;
  gap: 7px;
  font-size: 14px;
  font-weight: 550;
}
label span {
  color: var(--vp-c-brand-1);
}
select {
  min-width: 0;
  max-width: 55%;
  appearance: auto;
  cursor: pointer;
  border: 1px solid var(--vp-c-border);
  background: var(--vp-c-bg);
  padding: 5px 10px;
  border-radius: 7px;
  color: inherit;
}
.graph {
  display: flex;
  gap: 30px;
  align-items: center;
  overflow: auto;
  padding: 18px;
  margin-top: 12px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 10px 10px 0 0;
  background:
    radial-gradient(var(--vp-c-divider) 0.8px, transparent 1px) 0 0 / 12px 12px,
    var(--vp-c-bg-alt);
}
.level {
  position: relative;
  min-width: 90px;
  flex: 1;
  display: grid;
  gap: 8px;
}
.level + .level::before {
  content: "→";
  position: absolute;
  top: calc(50% - 12px);
  left: -21px;
  color: var(--vp-c-text-2);
  font-size: 18px;
  line-height: 24px;
}
.node {
  padding: 8px 10px;
  border: 1px solid var(--vp-c-border);
  border-radius: 8px;
  text-align: center;
  background: var(--vp-c-bg);
  font-weight: 600;
}
.node:hover,
.node[aria-pressed="true"] {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}
.node[aria-pressed="true"] {
  background:
    linear-gradient(var(--vp-c-brand-soft), var(--vp-c-brand-soft)),
    var(--vp-c-bg);
}
.commands {
  padding: 12px 14px;
  border: 1px solid var(--vp-c-divider);
  border-top: 0;
  border-radius: 0 0 10px 10px;
  font-size: 13px;
  color: var(--vp-c-text-2);
}
.commands b {
  color: var(--vp-c-brand-1);
}
.command {
  margin-top: 5px;
  color: var(--vp-c-text-1);
  white-space: pre-wrap;
}
.preview p {
  font-size: 13px;
  line-height: 1.55;
  margin: 10px 0 0;
  color: var(--vp-c-text-2);
}
.preview .warning {
  padding: 12px 14px;
  color: var(--vp-c-danger-1);
  background: var(--vp-c-danger-soft);
  border-radius: 8px;
}
@media (max-width: 480px) {
  .group {
    padding: 14px;
  }
  .graph {
    padding: 12px;
  }
}
</style>
