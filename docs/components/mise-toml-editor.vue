<script setup lang="ts">
import type { EditorState } from "@codemirror/state";
import TomlTokens from "./toml-tokens.vue";
// An editor for a mise.toml that knows the schema: hover a key or value to see what it is,
// type for completions, and see problems as they are made. The editor itself loads after the
// page, so until then, and without scripts, the highlighted example stays visible.
import {
  defineAsyncComponent,
  nextTick,
  onBeforeUnmount,
  onMounted,
  ref,
} from "vue";
import { copyText } from "./clipboard";
import { PARAM, decode, encode, playgroundUrl } from "./playground-url";

const PlaygroundToolbar = defineAsyncComponent(
  () => import("./playground-toolbar.vue"),
);
const ProjectPreview = defineAsyncComponent(
  () => import("./project-preview.vue"),
);
const detail = ref<HTMLElement | null>(null);
const inspecting = ref(false);
function showDetail(card: HTMLElement | null) {
  inspecting.value = !!card;
  detail.value?.replaceChildren(...(card ? [card] : []));
  if (card && props.share && window.matchMedia("(max-width: 820px)").matches) {
    // The preview stacks below the editor. Reveal the card without taking focus.
    void nextTick(() => detail.value?.scrollIntoView({ block: "nearest" }));
  }
}
function backToEditor() {
  view?.focus();
  root.value?.scrollIntoView({ block: "start" });
}
function goToPreview() {
  previewPane.value?.focus({ preventScroll: true });
  previewPane.value?.scrollIntoView({ block: "start" });
}
const previewText = ref("");
const loadedConfig = ref<string>();
const problems = ref<{ from: number; message: string }[]>();
const previewPane = ref<HTMLElement>();
const sample = ref("Build pipeline");
function jump(pos: number) {
  if (!view) return;
  view.dispatch({
    selection: { anchor: Math.min(pos, view.state.doc.length) },
    scrollIntoView: true,
  });
  view.focus();
  if (window.matchMedia("(max-width: 820px)").matches)
    root.value?.scrollIntoView({ block: "start" });
}
// Keep undo history, cursor and edits independent for each example.
let createState: ((text: string) => EditorState) | undefined;
let drafts: Map<string, EditorState> | undefined;
function replaceDoc(text: string, name: string, reset: boolean) {
  if (!view || !createState) return;
  drafts ??= new Map();
  drafts.set(sample.value, view.state);
  if (reset) drafts.delete(name);
  sample.value = name;
  problems.value = undefined;
  clearCopy();
  showDetail(null);
  view.setState(drafts.get(name) ?? createState(text));
  previewText.value = current = view.state.doc.toString();
  view.scrollDOM.scrollTop = 0;
}
const props = defineProps<{
  /** The config to start with. */
  code?: string;
  /** Show the config without letting it be edited; hover still works. */
  readonly?: boolean;
  /** Keep the config in the page's URL, so a link shares it. */
  share?: boolean;
  /** A bare code block that happens to have hover: no toolbar, and loaded when scrolled into view. */
  compact?: boolean;
  /** The file name shown above the config, from a ```toml [name] fence. */
  title?: string;
}>();

const host = ref<HTMLElement>();
const root = ref<HTMLElement>();
const ready = ref(false);
const failed = ref(false);
const copied = ref("");
let view: import("@codemirror/view").EditorView | undefined;
// Set when the page leaves while the editor is still loading, so it is not attached afterwards.
let unmounted = false;
// A fenced block ends with a newline that a code block hides but an editor shows as a last blank line.
const initial = props.compact
  ? (props.code ?? "").replace(/\n+$/, "")
  : (props.code ?? "");
let current = initial;

// Pages show hundreds of examples, so a compact one loads its editor only once it is near the screen.
function whenVisible(): Promise<void> {
  // The whole block, not the host below it: a tall example is in view before its host is.
  const el = root.value;
  if (!props.compact || !el || !("IntersectionObserver" in window)) {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) {
          observer.disconnect();
          resolve();
        }
      },
      { rootMargin: "400px" },
    );
    observer.observe(el);
    stopObserving = () => observer.disconnect();
  });
}
let stopObserving = () => {};

onMounted(async () => {
  let doc = initial;
  if (props.share) {
    const shared = new URLSearchParams(window.location.search).get(PARAM);
    if (shared !== null) loadedConfig.value = decode(shared);
    if (loadedConfig.value !== undefined) {
      doc = loadedConfig.value;
      sample.value = "Shared config";
    }
  }
  current = doc;
  if (props.share) previewText.value = doc;
  try {
    await whenVisible();
    if (unmounted) return;
    const { createEditor } = await import("../.vitepress/mise-toml/editor.ts");
    if (unmounted) return;
    const created = await createEditor(host.value!, {
      doc,
      readonly: props.readonly,
      compact: props.compact,
      onInspect: showDetail,
      onStateFactory: props.share
        ? (create) => {
            createState = create;
          }
        : undefined,
      onProblems: props.share
        ? (items) => {
            problems.value = items;
          }
        : undefined,
      onChange: (text) => {
        problems.value = undefined;
        if (props.share) previewText.value = text;
        current = text;
        clearCopy();
      },
    });
    if (unmounted) {
      created.destroy();
      return;
    }
    view = created;
    ready.value = true;
  } catch (error) {
    failed.value = true;
    throw error;
  }
});

onBeforeUnmount(() => {
  unmounted = true;
  stopObserving();
  view?.destroy();
});

// A delayed clipboard response belongs to the revision that requested it.
let copyRequest = 0;
function clearCopy() {
  copyRequest++;
  copied.value = "";
}
async function copy(text: string, what: string) {
  clearCopy();
  const request = copyRequest;
  const ok = await copyText(text);
  if (request === copyRequest) copied.value = ok ? what : "failed";
}

function copyConfig() {
  void copy(current, "config");
}

function copyLink() {
  const url = new URL(window.location.href);
  url.searchParams.set(PARAM, encode(current));
  url.hash = "";
  window.history.replaceState(window.history.state, "", url);
  void copy(url.toString(), "link");
}

// The playground takes the config from the URL, the same as a shared link.
function openPlayground() {
  window.open(playgroundUrl(props.code ?? ""), "_blank", "noopener");
}

function reset() {
  if (!view) return;
  view.dispatch({
    changes: { from: 0, to: view.state.doc.length, insert: props.code ?? "" },
  });
}
</script>

<template>
  <PlaygroundToolbar
    v-if="share && ready"
    :text="previewText"
    :original="initial"
    :shared="loadedConfig"
    :sample="sample"
    :copied="copied"
    @replace="replaceDoc"
    @copy="copyConfig"
    @share="copyLink"
  />
  <div
    ref="root"
    class="mise-toml-editor"
    :class="{ ready, compact, titled: !!title }"
  >
    <div v-if="share && ready" class="pane-heading">
      <strong>mise.toml</strong>
      <span v-if="!problems">Checking…</span>
      <span v-else-if="!problems.length" class="checked"
        >✓ No schema issues</span
      >
      <button
        type="button"
        v-else
        class="issue"
        @click="jump(problems[0].from)"
      >
        {{ problems.length }} {{ problems.length === 1 ? "issue" : "issues" }} ↓
      </button>
    </div>
    <div v-if="title" class="mte-title">{{ title }}</div>
    <pre
      v-if="!ready"
      class="mte-fallback"
    ><code><TomlTokens :code="initial" /></code></pre>
    <div ref="host" class="mte-host" />
    <span v-if="compact" class="mte-corner">
      <button
        type="button"
        aria-label="Edit in the playground"
        title="Edit in the playground"
        @click="openPlayground"
      >
        <svg viewBox="0 0 24 24" aria-hidden="true">
          <path
            d="M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5"
          />
        </svg>
      </button>
      <button
        type="button"
        :aria-label="copied === 'config' ? 'Copied' : 'Copy code'"
        :title="copied === 'config' ? 'Copied' : 'Copy code'"
        @click="copyConfig"
      >
        <svg v-if="copied === 'config'" viewBox="0 0 24 24" aria-hidden="true">
          <path d="M5 12.5l4.5 4.5L19 7.5" />
        </svg>
        <svg v-else viewBox="0 0 24 24" aria-hidden="true">
          <path
            d="M9 9h10a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H9a1 1 0 0 1-1-1V10a1 1 0 0 1 1-1zM16 9V5a1 1 0 0 0-1-1H5a1 1 0 0 0-1 1v10a1 1 0 0 0 1 1h3"
          />
        </svg>
      </button>
    </span>
    <div v-if="ready && share" class="play-hints">
      <button
        v-for="(problem, i) in problems?.slice(0, 5)"
        :key="i"
        type="button"
        class="issue"
        @click="jump(problem.from)"
      >
        Line {{ previewText.slice(0, problem.from).split("\n").length }} ·
        {{ problem.message }}
      </button>
      <span v-if="problems && problems.length > 5"
        >Showing the first five issues.</span
      >
      <span
        >Click a key to inspect it. <kbd>Ctrl</kbd> + <kbd>Space</kbd> suggests
        keys.</span
      >
      <button type="button" class="jump" @click="goToPreview">Preview ↓</button>
    </div>
    <div v-if="ready && !compact && !share" class="mte-toolbar">
      <span class="mte-hint">
        {{
          readonly
            ? "Click a key or press Ctrl/⌘ + Enter to inspect it."
            : "Click a key or press Ctrl/⌘ + Enter to inspect it. Ctrl + Space suggests keys."
        }}
      </span>
      <span class="mte-actions">
        <button type="button" @click="copyConfig">
          {{ copied === "config" ? "Copied" : "Copy" }}
        </button>
        <button v-if="!readonly" type="button" @click="reset">Reset</button>
      </span>
    </div>
    <div v-if="!share" ref="detail" class="mte-detail" aria-live="polite" />
    <p v-if="failed" class="mte-hint">
      The editor could not load. You can still select and copy the example.
    </p>
  </div>
  <div
    v-if="share && ready"
    class="preview-pane"
    ref="previewPane"
    tabindex="-1"
  >
    <div v-show="inspecting" class="pinned">
      <button
        type="button"
        aria-label="Close key reference"
        @click="showDetail(null)"
      >
        ×
      </button>
      <div ref="detail" class="mte-detail" aria-live="polite" />
    </div>
    <ProjectPreview :key="sample" :text="previewText" @back="backToEditor" />
  </div>
</template>

<style>
.mise-toml-editor {
  margin: 16px 0;
}

.mise-toml-editor.compact {
  position: relative;
  margin: 16px 0;
}

/* Like the copy button on a plain code block: in the corner, shown on hover or focus. */
.mise-toml-editor .mte-corner {
  position: absolute;
  top: 8px;
  right: 8px;
  z-index: 5;
  display: flex;
  gap: 6px;
  opacity: 0;
  transition: opacity 0.25s;
}

.mise-toml-editor .mte-corner button {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 32px;
  height: 32px;
  border: 1px solid var(--vp-code-copy-code-border-color, var(--vp-c-divider));
  border-radius: 4px;
  background: var(--vp-code-copy-code-bg, var(--vp-code-block-bg));
  color: var(--vp-c-text-2);
}

.mise-toml-editor .mte-corner svg {
  width: 16px;
  height: 16px;
  fill: none;
  stroke: currentColor;
  stroke-width: 2;
  stroke-linecap: round;
  stroke-linejoin: round;
}

/* A titled block has a 40px title bar with room for the buttons, so they sit in it and stay
   visible instead of covering the first line of code. */
.mise-toml-editor.titled .mte-corner {
  top: 4px;
  opacity: 1;
}

.mise-toml-editor.titled .mte-corner button {
  border-color: transparent;
  background: transparent;
}

.mise-toml-editor.titled .mte-title {
  padding-right: 88px;
}

/* A code group's tab shows the title, so the block has no title bar to hold them. */
.vp-code-group .mise-toml-editor.titled .mte-corner {
  top: 8px;
  opacity: 0;
}

.vp-code-group .mise-toml-editor.titled .mte-corner button {
  border-color: var(--vp-code-copy-code-border-color, var(--vp-c-divider));
  background: var(--vp-code-copy-code-bg, var(--vp-code-block-bg));
}

.mise-toml-editor.compact:hover .mte-corner,
.mise-toml-editor .mte-corner:focus-within,
.vp-code-group .mise-toml-editor.compact:hover .mte-corner,
.vp-code-group .mise-toml-editor .mte-corner:focus-within {
  opacity: 1;
}

/* Touch screens have no hover to reveal them, and a pointer cannot move away to uncover the
   code, so a block without a title bar gives the buttons a row of their own above the code. */
@media (hover: none) {
  .mise-toml-editor.compact {
    display: flex;
    flex-direction: column;
  }

  .mise-toml-editor.compact .mte-title {
    order: 0;
  }

  .mise-toml-editor.compact:not(.titled) .mte-corner,
  .vp-code-group .mise-toml-editor.titled .mte-corner {
    position: static;
    order: 1;
    justify-content: flex-end;
    padding: 6px 8px 0;
    background: var(--vp-code-block-bg);
    border-radius: 8px 8px 0 0;
    opacity: 1;
  }

  .mise-toml-editor.compact .mte-fallback,
  .mise-toml-editor.compact .mte-host {
    order: 2;
  }

  .mise-toml-editor.compact .mte-hint {
    order: 3;
  }
}

.mise-toml-editor .mte-corner button:hover {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-text-1);
}

.vp-code-group .mise-toml-editor .mte-title {
  display: none;
}

.mise-toml-editor .mte-title {
  display: flex;
  align-items: center;
  box-sizing: border-box;
  height: 40px;
  padding: 0 24px;
  background: var(--vp-code-tab-bg);
  border-radius: 8px 8px 0 0;
  border-bottom: 1px solid var(--vp-code-tab-divider);
  color: var(--vp-code-tab-text-color);
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
}

.mise-toml-editor .mte-fallback {
  margin: 0;
  padding: 20px 24px;
  background: var(--vp-code-block-bg);
  border-radius: 8px;
  overflow-x: auto;
  font-family: var(--vp-font-family-mono);
  font-size: var(--vp-code-font-size);
  line-height: 1.7;
}

.mise-toml-editor:not(.compact) .mte-host .cm-editor {
  max-height: 32em;
}

.mise-toml-editor .mte-toolbar {
  display: flex;
  flex-wrap: wrap;
  gap: 4px 12px;
  justify-content: space-between;
  align-items: center;
  margin-top: 6px;
  font-size: 13px;
}

.mise-toml-editor .mte-hint {
  color: var(--vp-c-text-3);
  font-size: 13px;
}

.mise-toml-editor .mte-actions {
  display: flex;
  gap: 6px;
}

.mise-toml-editor .mte-actions button {
  padding: 2px 10px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 6px;
  color: var(--vp-c-text-2);
}

.mise-toml-editor .mte-actions button:hover {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-text-1);
}

.mte-detail:not(:empty) {
  border-left: 3px solid var(--vp-c-brand-1);
  background: var(--vp-c-bg-soft);
  overflow-wrap: anywhere;
}
.mte-detail .mte-card {
  max-width: none;
}
/* The hover card: its tooltip lives inside the editor, so these apply there. */
.mte-card {
  max-width: min(32em, 80vw);
  padding: 8px 12px;
  font-size: 14px;
  line-height: 1.5;
}

.mte-card .mte-head {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 4px 8px;
}

.mte-card .mte-path {
  font-weight: 600;
  overflow-wrap: anywhere;
}

.mte-card .mte-type {
  color: var(--vp-c-text-2);
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
}

.mte-card .mte-badge {
  padding: 0 6px;
  border-radius: 8px;
  font-size: 12px;
  font-weight: 500;
}

.mte-card .mte-deprecated {
  background: var(--vp-c-danger-soft);
  color: var(--vp-c-danger-1);
}

.mte-card .mte-experimental {
  background: var(--vp-c-warning-soft);
  color: var(--vp-c-warning-1);
}

.mte-card .mte-desc,
.mte-card .mte-meta {
  margin-top: 4px;
  color: var(--vp-c-text-2);
}

/* Scoped to the editor: it sits in a code block, and `.vp-doc [class*='language-'] code`
   would make each of these a full-width block with the block's padding. */
.mise-toml-editor .mte-card code,
.mise-toml-editor .cm-completionInfo code {
  display: inline;
  width: auto;
  min-width: 0;
  padding: 1px 4px;
  border-radius: 4px;
  background: var(--vp-c-default-soft);
  color: inherit;
  font-family: var(--vp-font-family-mono);
  font-size: 0.9em;
  line-height: inherit;
}

.mise-toml-editor .mte-card code.mte-chosen {
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
}

.mte-card .mte-ref {
  display: inline-block;
  margin-top: 6px;
  font-size: 13px;
  color: var(--vp-c-brand-1);
}
</style>
