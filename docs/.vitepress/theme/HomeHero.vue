<script setup lang="ts">
import { computed, onUnmounted, ref } from "vue";
import { copyText } from "../../components/clipboard";
import { playgroundUrl } from "../../components/playground-url";
import { data as showreel } from "../showreel.data";

// Preview builds without MP4s can still link to the published player.
const videoLink = showreel ? "/#showreel" : "https://mise.jdx.dev/#showreel";

const examples = [
  {
    name: "Node.js",
    tool: "node",
    version: "24",
    variable: "NODE_ENV",
    value: "development",
    run: "node -p process.env.NODE_ENV",
  },
  {
    name: "Python",
    tool: "python",
    version: "3.14",
    variable: "PYTHONUSERBASE",
    value: "./.local",
    run: "python -m site --user-base",
  },
  {
    name: "Bun",
    tool: "bun",
    version: "1",
    variable: "PORT",
    value: "3000",
    run: "bun -p Bun.env.PORT",
  },
];
const active = ref(examples[0]);
const lines = computed(() => [
  "[tools]",
  `${active.value.tool} = "${active.value.version}"`,
  "",
  "[env]",
  `${active.value.variable} = "${active.value.value}"`,
  "",
  "[tasks.check]",
  `run = "${active.value.run}"`,
]);
const copyState = ref("Copy");
const installCommand = "curl -fsSL https://mise.run | sh";
const installCode = ref<HTMLElement | null>(null);
let copyTimeout: ReturnType<typeof setTimeout> | undefined;

async function copyInstall() {
  const copied = await copyText(installCommand);
  clearTimeout(copyTimeout);
  if (!installCode.value) return;
  if (copied) {
    copyState.value = "Copied!";
    copyTimeout = setTimeout(() => (copyState.value = "Copy"), 2500);
  } else {
    const selection = window.getSelection();
    if (selection) {
      installCode.value.focus({ preventScroll: true });
      const range = document.createRange();
      range.selectNodeContents(installCode.value);
      selection.removeAllRanges();
      selection.addRange(range);
      copyState.value = "Press Ctrl/Cmd+C";
    } else {
      copyState.value = "Select to copy";
    }
  }
}
onUnmounted(() => clearTimeout(copyTimeout));
</script>

<template>
  <section class="home-hero" aria-labelledby="home-title">
    <div class="hero-copy">
      <div class="hero-top">
        <p class="hero-name">mise-en-place <span>/meez/</span></p>
        <a href="/mise-en-place.html"
          ><span aria-hidden="true">♫</span> mise run music video</a
        >
      </div>
      <h1 id="home-title">
        Your dev setup,<br />
        <em
          >in one file.<svg aria-hidden="true" viewBox="0 0 330 18" fill="none">
            <path
              d="M4 15C87 2 205 -1 326 10C229 6 99 9 22 17Z"
              fill="currentColor"
            /></svg
        ></em>
      </h1>
      <p class="hero-lede">
        mise installs your tools, loads environment variables, and runs tasks
        from a single <code>mise.toml</code>. Share it across your shell,
        editor, and CI.
      </p>
      <div class="hero-actions">
        <a class="hero-start" href="/learn/"
          >Get started <span aria-hidden="true">→</span></a
        >
        <a :href="videoLink"
          ><svg aria-hidden="true" width="18" height="18" viewBox="0 0 18 18">
            <circle
              cx="9"
              cy="9"
              r="8"
              fill="none"
              stroke="currentColor"
              stroke-width="1.5"
            />
            <path d="M7 5.5v7L13 9Z" fill="currentColor" /></svg
          >Watch video tour</a
        >
      </div>
      <div class="hero-install">
        <span aria-hidden="true">$</span>
        <code ref="installCode" tabindex="-1">{{ installCommand }}</code>
        <button
          type="button"
          aria-label="Copy mise install command"
          @click="copyInstall"
        >
          <svg
            v-if="copyState === 'Copy'"
            width="18"
            height="18"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.8"
            aria-hidden="true"
          >
            <rect x="8" y="8" width="13" height="13" rx="2" />
            <path
              d="M15 5V4a1 1 0 0 0-1-1H4a1 1 0 0 0-1 1v10a1 1 0 0 0 1 1h1"
            />
          </svg>
          <span aria-live="polite">{{
            copyState === "Copy" ? "" : copyState
          }}</span>
        </button>
      </div>
      <p class="hero-install-note">
        macOS &amp; Linux ·
        <a href="/installing-mise.html#windows">Windows</a> ·
        <a href="/installing-mise.html">All install methods</a>
      </p>
    </div>
    <div class="hero-editor">
      <div class="editor-head">
        <span>mise.toml</span>
        <div role="group" aria-label="Example runtime">
          <button
            v-for="example in examples"
            :key="example.tool"
            type="button"
            :aria-pressed="active.tool === example.tool"
            @click="active = example"
          >
            {{ example.name }}
          </button>
        </div>
      </div>
      <div aria-live="polite" aria-atomic="true">
        <pre><code><span v-for="(line, i) in lines" :key="i" class="editor-line"><template v-if="line.includes(' = ')">{{ line.split(' = ')[0] }} = <span class="editor-value">{{ line.split(' = ')[1] }}</span></template><span v-else class="editor-heading">{{ line }}</span>
</span></code></pre>
        <div class="editor-result">
          <code
            ><span aria-hidden="true">$</span> mise run check<br />{{
              active.value
            }}</code
          >
          <a :href="playgroundUrl(lines.join('\n'))"
            >Edit in playground <span aria-hidden="true">→</span></a
          >
        </div>
      </div>
    </div>
  </section>
  <nav class="hero-guides" aria-label="What mise manages">
    <a href="/dev-tools/" class="pillar-tools">
      <svg viewBox="0 0 24 24" aria-hidden="true">
        <path
          d="m12 2 9 5v10l-9 5-9-5V7l9-5ZM3 7l9 5 9-5m-9 5v10M7.5 4.5l9 5"
        />
      </svg>
      <strong>Dev tools</strong>
      Pin versions per project
    </a>
    <a href="/environments/" class="pillar-env">
      <svg viewBox="0 0 24 24" aria-hidden="true">
        <path d="M3 7h3m6 0h9M3 17h9m6 0h3" />
        <circle cx="9" cy="7" r="3" />
        <circle cx="15" cy="17" r="3" />
      </svg>
      <strong>Environments</strong>
      Load variables and secrets
    </a>
    <a href="/tasks/" class="pillar-tasks">
      <svg viewBox="0 0 24 24" aria-hidden="true">
        <rect x="2" y="4" width="20" height="16" rx="3" />
        <path d="m6 9 3 3-3 3m6 0h5" />
      </svg>
      <strong>Tasks</strong>
      Run commands in parallel
    </a>
    <a href="/bootstrap.html" class="pillar-boot">
      <svg viewBox="0 0 24 24" aria-hidden="true">
        <rect x="2" y="3" width="20" height="14" rx="2" />
        <path d="M12 17v4m-5 0h10M9 10l2 2 4-4" />
      </svg>
      <strong>Bootstrap</strong>
      Set up a new machine
    </a>
  </nav>
</template>
