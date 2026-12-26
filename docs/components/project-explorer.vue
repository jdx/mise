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
    <label
      >Working directory
      <select v-model="folder">
        <option v-for="(dir, i) in folders" :key="dir" :value="i">
          {{ dir }}
        </option>
      </select>
    </label>
    <div v-for="(file, i) in visible" :key="file.name" class="file">
      <label
        ><input type="checkbox" v-model="enabled[i]" />{{ file.name }}</label
      >
      <code v-if="file.node"
        ><TomlTokens :code="`tools.node = &quot;${file.node}&quot;`"
      /></code>
      <code v-if="file.guest"
        ><TomlTokens :code="`env.GUEST = &quot;${file.guest}&quot;`"
      /></code>
    </div>
    <label
      ><input type="checkbox" v-model="lock" />Install with --locked (only Node
      24.11.0 recorded)</label
    >
    <label
      >Run with
      <select v-model="mode">
        <option>Activated shell</option>
        <option>Shims</option>
        <option>mise exec</option>
      </select>
    </label>
    <div class="result" aria-live="polite">
      <b>Node request</b> {{ tool?.node ?? "none" }} {{ tool?.name }}<br />
      <b>GUEST</b> {{ env?.guest ?? "unset" }} {{ env?.name }}
      <p v-if="blocked">
        Install stops. Node 22 has no matching entry. Check the request before
        updating the lockfile.
      </p>
      <p v-else-if="!tool">
        No Node request. A system executable may still be available.
      </p>
      <template v-else>
        <div class="path">PATH · first match →</div>
        <code>{{
          mode === "Shims" ? "…/shims" : "…/installs/node/" + version + "/bin"
        }}</code>
        → <code>/usr/bin</code>
        <p>
          {{ mode === "mise exec" ? "mise exec -- " : "" }}node --version →
          <strong>v{{ version }}</strong>
        </p>
        {{
          mode === "Shims"
            ? "The shim resolves Node and loads the variables for its child."
            : mode === "mise exec"
              ? "Only the launched process tree receives this PATH and environment."
              : "Your current shell receives both at the prompt."
        }}
      </template>
    </div>
  </section>
</template>

<style scoped>
.explorer {
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  overflow-wrap: anywhere;
  font-size: 14px;
}
label {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
  font-weight: 600;
  padding: 10px 16px;
}
select {
  margin-left: auto;
  appearance: auto;
  background: var(--vp-c-bg-soft);
  border-radius: 6px;
  padding: 6px;
  color: inherit;
}
input {
  appearance: auto;
  accent-color: var(--vp-c-brand-1);
  width: 16px;
  height: 16px;
}
.file {
  border-top: 1px solid var(--vp-c-divider);
  padding: 0 16px 10px;
}
.file label {
  padding-left: 0;
}
.file code {
  margin-right: 6px;
  display: inline-block;
}
.result {
  background: var(--vp-c-brand-soft);
  padding: 16px;
  border-radius: 0 0 12px 12px;
}
.path {
  margin-top: 12px;
  font-weight: 600;
}
.result p {
  margin: 8px 0;
}
</style>
