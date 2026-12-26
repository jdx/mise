<script setup lang="ts">
import TomlTokens from "./toml-tokens.vue";
import { computed, ref, watch } from "vue";
import {
  platforms,
  projectConfig,
  runtimes,
  shells,
  type Shell,
} from "./setup-plan";
import { playgroundUrl } from "./playground-url";
import { copyText } from "./clipboard";

const platform = ref<keyof typeof platforms>("macOS");
const shell = ref<Shell>("Zsh");
const selected = ref(["node"]);
watch(platform, (os) => {
  shell.value = platforms[os][0];
});
const windows = computed(() => platform.value === "Windows");
const config = computed(() => projectConfig(selected.value));
const steps = computed(() => [
  {
    title: "Install mise",
    body: windows.value
      ? "irm https://mise.run/powershell | iex"
      : "curl -fsSL https://mise.run | sh",
    note: windows.value
      ? "Open a new PowerShell window so mise is on PATH."
      : "The installer puts mise in ~/.local/bin.",
  },
  {
    title: "Activate " + shell.value,
    body: shells[shell.value].activate,
    note:
      "Add this line once to " +
      shells[shell.value].profile +
      " and open a new shell." +
      (shell.value === "Bash" && platform.value === "macOS"
        ? " For a login shell, make sure ~/.bash_profile sources ~/.bashrc."
        : ""),
  },
  {
    title: "Save mise.toml",
    body: config.value,
    note: "Start in an empty project folder. Keep any existing config and merge the entries you need.",
  },
  {
    title: "Check your tools",
    body: "mise install\nmise run versions",
    note: "Review the file before trusting it when prompted. Each tool should print its version. The first install can take a few minutes.",
  },
]);
const message = ref("");
watch(steps, () => {
  message.value = "";
});
async function copy(body: string) {
  const ok = await copyText(body);
  message.value = ok ? body : "failed";
}
</script>

<template>
  <div class="planner">
    <div class="choices">
      <label
        >Operating system<select v-model="platform">
          <option v-for="(_, os) in platforms" :key="os">{{ os }}</option>
        </select></label
      >
      <label
        >Shell<select v-model="shell">
          <option v-for="s in platforms[platform]" :key="s">{{ s }}</option>
        </select></label
      >
      <fieldset>
        <legend>Languages</legend>
        <label v-for="runtime in runtimes" :key="runtime.tool">
          <input type="checkbox" v-model="selected" :value="runtime.tool" />
          {{ runtime.name }}</label
        >
      </fieldset>
    </div>
    <p v-if="!config" role="status">
      Select at least one language for your project.
    </p>
    <ol v-else>
      <li v-for="step in steps" :key="step.title">
        <div class="bar">
          <strong>{{ step.title }}</strong>
          <button
            type="button"
            @click="copy(step.body)"
            :aria-label="'Copy ' + step.title"
          >
            {{ message === step.body ? "Copied" : "Copy" }}
          </button>
        </div>
        <p>{{ step.note }}</p>
        <pre><code><TomlTokens v-if="step.body===config" :code="config" /><template v-else>{{step.body}}</template></code></pre>
        <div v-if="step.body === config" class="links">
          <a
            download="mise.toml"
            :href="
              'data:text/plain;charset=utf-8,' + encodeURIComponent(config)
            "
            >↓ Download mise.toml</a
          >
          <a :href="playgroundUrl(config)">Edit in playground →</a>
        </div>
      </li>
    </ol>
    <p v-if="message === 'failed'" role="status">
      Select the text and copy it manually.
    </p>
  </div>
</template>
<style scoped>
.choices {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 18px;
  background: var(--vp-c-bg-alt);
  padding: 22px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 16px;
}
label,
legend,
.links,
button {
  font-size: 14px;
  font-weight: 650;
}
select {
  appearance: auto;
  background: var(--vp-c-bg);
  border: 1px solid var(--vp-c-border);
  border-radius: 8px;
  padding: 9px;
  margin-top: 6px;
  display: block;
  width: 100%;
}
fieldset {
  grid-column: 1/-1;
  border: none;
  min-width: 0;
  padding: 0;
  display: flex;
  gap: 8px;
  flex-wrap: wrap;
}
legend {
  margin-bottom: 8px;
}
fieldset label {
  display: flex;
  align-items: center;
  gap: 7px;
  cursor: pointer;
  background: var(--vp-c-bg);
  padding: 6px 12px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 8px;
}
fieldset label:has(:checked) {
  color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-soft);
  border-color: currentColor;
}
input {
  accent-color: var(--vp-c-brand-1);
}
.planner ol {
  list-style: none;
  counter-reset: step;
  padding: 0;
}
.planner li {
  margin: 0;
  padding: 24px 0 24px 42px;
  position: relative;
  border-bottom: 1px solid var(--vp-c-divider);
}
li::before {
  counter-increment: step;
  content: counter(step);
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
  position: absolute;
  left: 0;
  border-radius: 50%;
  width: 30px;
  text-align: center;
  font: 600 14px/30px var(--vp-font-family-mono);
}
.bar,
.links {
  display: flex;
  align-items: center;
  gap: 12px;
  flex-wrap: wrap;
}
.bar {
  justify-content: space-between;
  font-size: 18px;
}
button {
  color: var(--vp-c-brand-1);
  padding: 4px 10px;
  background: var(--vp-c-bg-soft);
  border-radius: 6px;
}
button:hover {
  text-decoration: underline;
}
.planner p {
  color: var(--vp-c-text-2);
  font-size: 15px;
  margin: 8px 0;
}
pre {
  background: var(--vp-code-block-bg);
  padding: 14px;
  border-radius: 10px;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  font: 14px/1.7 var(--vp-font-family-mono);
}
.links {
  margin-top: 12px;
}
@media (max-width: 480px) {
  .choices {
    grid-template-columns: 1fr;
  }
  .planner li {
    padding-left: 0;
  }
  .bar {
    padding-left: 40px;
  }
}
</style>
