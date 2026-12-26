<script setup lang="ts">
import TomlTokens from "./toml-tokens.vue";
import { computed, ref } from "vue";

const files = [
  { name: "~/.config/mise/config.toml", node: "22", guest: "world" },
  { name: "~/app/mise.toml", node: "24", guest: "team" },
  { name: "~/app/mise.local.toml", node: "22", guest: "" },
  { name: "~/app/site/mise.toml", node: "", guest: "site" },
];
const folders = ["~", "~/app", "~/app/site"];
const folder = ref(1);
const enabled = ref([true, true, true, true]);
const mode = ref("Activated shell");
const lock = ref(false);
const visible = computed(() => files.slice(0, [1, 3, 4][folder.value]));
const active = computed(() =>
  visible.value.filter((_, i) => enabled.value[i]).reverse(),
);
const tool = computed(() => active.value.find((file) => file.node));
const env = computed(() => active.value.find((file) => file.guest));
const version = computed(() => {
  if (!tool.value) return "";
  if (tool.value.node === "22") return "22.14.0";
  return lock.value ? "24.11.0" : "24.10.0";
});
const blocked = computed(() => lock.value && tool.value?.node === "22");
</script>

<template>
  <section class="explorer" aria-label="Sample project">
    <div class="controls">
      <label
        >Working directory
        <select v-model="folder">
          <option v-for="(dir, i) in folders" :key="dir" :value="i">
            {{ dir }}
          </option>
        </select>
      </label>
      <label
        >Run with
        <select v-model="mode">
          <option>Activated shell</option>
          <option>Shims</option>
          <option>mise exec</option>
        </select>
      </label>
    </div>
    <div class="inputs">
      <div class="heading">
        Config files <span>Later files take precedence</span>
      </div>
      <label v-for="(file, i) in visible" :key="file.name" class="file">
        <input type="checkbox" v-model="enabled[i]" :aria-label="file.name" />
        <span>
          <span class="filename">{{ file.name }}</span>
          <span class="values">
            <code v-if="file.node"
              ><TomlTokens :code="`tools.node = &quot;${file.node}&quot;`"
            /></code>
            <code v-if="file.guest"
              ><TomlTokens :code="`env.GUEST = &quot;${file.guest}&quot;`"
            /></code>
          </span>
        </span>
      </label>
      <label class="file lock">
        <input type="checkbox" v-model="lock" />
        <span
          >Install with <code>--locked</code>
          <span class="note">The lockfile only lists Node 24.11.0.</span>
        </span>
      </label>
    </div>
    <div class="result" aria-live="polite">
      <div class="terminal" :class="{ blocked, empty: !tool }">
        <template v-if="blocked">
          <div>mise install --locked</div>
          <strong>Install blocked</strong>
          <span
            >Node 22 has no lockfile entry. Check the request before updating
            the lockfile.</span
          >
        </template>
        <template v-else-if="!tool">
          <div>mise ls --current</div>
          <strong>No Node request</strong>
          <span>A system executable may still be available.</span>
        </template>
        <template v-else>
          <div>
            {{ mode === "mise exec" ? "mise exec -- " : "" }}node --version
          </div>
          <strong>v{{ version }}</strong>
          <span v-if="lock">From mise.lock</span>
        </template>
      </div>
      <dl>
        <dt>Node request</dt>
        <dd><b>{{ tool?.node ?? "none" }}</b><span>{{ tool?.name }}</span></dd>
        <dt>GUEST</dt>
        <dd><b>{{ env?.guest ?? "unset" }}</b><span>{{ env?.name }}</span></dd>
      </dl>
      <div v-if="tool && !blocked" class="path">
        <div class="heading">PATH <span>Search order</span></div>
        <div class="entry first">
          <code>{{
            mode === "Shims" ? "…/shims" : "…/installs/node/" + version + "/bin"
          }}</code>
          <span>First match</span>
        </div>
        <div class="entry"><code>/usr/bin</code></div>
        <div class="note">
          {{
            mode === "Shims"
              ? "The shim resolves Node and loads variables for its child process."
              : mode === "mise exec"
                ? "Only the command and its children get this PATH and environment."
                : "Your shell gets this PATH and environment at the next prompt."
          }}
        </div>
      </div>
    </div>
  </section>
</template>

<style scoped>
.explorer {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  align-items: start;
  gap: 16px;
  font-size: 14px;
  line-height: 1.55;
  overflow-wrap: anywhere;
}
.controls,
.controls label,
.heading,
.values,
dd,
.entry {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px 12px;
}
.controls {
  grid-column: 1 / -1;
  justify-content: space-between;
  font-weight: 600;
}
select {
  appearance: auto;
  color: var(--vp-c-text-1);
  background: var(--vp-c-bg);
  border: 1px solid var(--vp-c-border);
  border-radius: 9px;
  padding: 7px 12px;
  cursor: pointer;
}
select:hover {
  border-color: var(--vp-c-brand-1);
}
.inputs,
.result {
  border: 1px solid var(--vp-c-border);
  border-radius: 15px;
  overflow: hidden;
  box-shadow: 0 6px 20px -15px #1b122c55;
}
.heading {
  font-weight: 650;
  font-size: 15px;
  justify-content: space-between;
}
.inputs .heading,
.terminal {
  background: var(--vp-c-bg-alt);
  padding: 16px 22px;
}
.heading span,
.note {
  display: block;
  color: var(--vp-c-text-2);
  font-weight: 400;
  font-size: 13px;
}
.file {
  display: grid;
  grid-template-columns: auto minmax(0, 1fr);
  gap: 13px;
  border-top: 1px solid var(--vp-c-divider);
  padding: 16px 22px;
  font-weight: 600;
  cursor: pointer;
}
.file:hover {
  background: var(--vp-c-bg-soft);
}
input {
  appearance: auto;
  accent-color: var(--vp-c-brand-1);
  width: 17px;
  height: 17px;
  margin: 2px 0 0;
  cursor: pointer;
}
.file:not(.lock) input:not(:checked) + span {
  opacity: 0.75;
}
.filename,
.terminal div,
.terminal strong,
dd {
  font-family: var(--vp-font-family-mono);
}
.values {
  margin-top: 6px;
  gap: 4px 18px;
}
.explorer code {
  background: none;
  padding: 0;
  font-size: 13px;
  font-weight: 400;
  color: inherit;
}
.lock .note {
  margin-top: 4px;
}
.terminal div {
  color: var(--vp-c-text-2);
}
.terminal div::before {
  content: "$ ";
  color: var(--vp-c-brand-1);
}
.terminal strong {
  display: block;
  margin-top: 4px;
  font-size: 26px;
  letter-spacing: -0.04em;
  color: var(--vp-c-green-1);
}
.terminal.empty strong {
  color: var(--vp-c-text-1);
}
.terminal.blocked strong {
  color: var(--vp-c-yellow-1);
}
.result dl,
.path {
  border-top: 1px solid var(--vp-c-divider);
  margin: 0;
  padding: 18px 22px;
}
.result dl {
  display: grid;
  grid-template-columns: auto 1fr;
  align-items: baseline;
  gap: 14px 20px;
}
dt {
  font-weight: 600;
}
dd {
  margin: 0;
  gap: 4px 12px;
}
dd b {
  min-width: 5ch;
  color: var(--vp-c-indigo-1);
}
dd span {
  font-size: 13px;
  color: var(--vp-c-text-2);
}
.path .heading {
  margin-bottom: 8px;
}
.entry {
  position: relative;
  padding: 4px 0 4px 20px;
  color: var(--vp-c-text-2);
}
.entry::before {
  content: "";
  position: absolute;
  left: 0;
  top: 11px;
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--vp-c-border);
}
.first {
  color: var(--vp-c-text-1);
}
.first::before {
  background: var(--vp-c-green-1);
}
.first::after {
  content: "";
  position: absolute;
  top: 19px;
  bottom: -11px;
  left: 3px;
  border-left: 2px solid var(--vp-c-divider);
}
.first span {
  color: var(--vp-c-green-1);
  font-size: 12px;
  font-weight: 600;
}
.path .note {
  margin-top: 10px;
}
@media (max-width: 920px) {
  .explorer {
    grid-template-columns: minmax(0, 1fr);
  }
}
@media (max-width: 560px) {
  .controls label {
    width: 100%;
    justify-content: space-between;
  }
  .file,
  .inputs .heading,
  .terminal,
  .result dl,
  .path {
    padding: 14px;
  }
  .result dl {
    gap: 10px;
  }
  .result dd {
    display: grid;
    gap: 0;
  }
}
</style>
