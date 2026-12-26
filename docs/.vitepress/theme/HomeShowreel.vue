<script setup lang="ts">
// Adapted from jdx/hk@37937824 docs/.vitepress/theme/HomeShowreel.vue.
//
// The reel is rendered to MP4 files by `mise run docs:showreel` (the docs
// deploy runs it), so this is a plain video player. Builds without a render
// leave the section out, and the page is what it was before the reel. Only
// showreel.data.ts is imported here: it draws nothing, so it is safe to
// server-render.
import { guides, chapterUrl } from "./tour";
import { withBase } from "vitepress";
import { computed, nextTick, onMounted, onUnmounted, ref } from "vue";
import { data as showreel } from "../showreel.data";

/** 3:26 as "3 minutes 26 seconds", for the labels a screen reader reads. */
function spoken(seconds: number) {
  const s = Math.round(seconds);
  const [m, r] = [Math.floor(s / 60), s % 60];
  const unit = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;
  return [m && unit(m, "minute"), r && unit(r, "second")]
    .filter(Boolean)
    .join(" ");
}
/** A chapter's start as the player shows it, 0:19. */
const clock = (seconds: number) => {
  const s = Math.floor(seconds + 1e-6);
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
};
const edition = ref<"tour" | "overview">("tour");
const chosen = computed(() =>
  edition.value === "overview" && showreel?.overview
    ? showreel.overview
    : showreel,
);
const length = computed(() =>
  chosen.value ? spoken(chosen.value.seconds) : "",
);
const runtime = computed(() =>
  chosen.value ? clock(chosen.value.seconds) : "",
);
const chapters = computed(() =>
  (chosen.value?.chapters ?? []).map((c) => ({
    ...c,
    at: clock(c.start),
    guide: guides[c.id],
    text: c.text || guides[c.id]?.description,
  })),
);

// The page is served with the 60 fps file, which plays everywhere. Once it is
// mounted, and before anyone presses play, it switches to the 120 fps file if
// the browser says it decodes that smoothly and power-efficiently (in
// practice, in hardware). This tests the decoder, not the display, so a
// capable 60 Hz screen gets the larger file too. Nothing downloads until play.
const player = ref<HTMLVideoElement>();
const button = ref<HTMLButtonElement>();
const highFrameRate = ref("");
const src = computed(() =>
  edition.value === "tour" && highFrameRate.value
    ? highFrameRate.value
    : (chosen.value?.src ?? ""),
);
let pendingSeek: number | undefined;
const position = ref(0);
const current = computed(() =>
  chapters.value.findLast((c) => c.start <= position.value),
);
function updatePosition() {
  if (player.value && pendingSeek === undefined && started.value)
    position.value = player.value.currentTime;
}
function guideUrl(page: string) {
  return withBase(
    "/" + page.replace(/index\.md$/, "").replace(/\.md$/, ".html"),
  );
}

// The native controls keep a fixed height while the video shrinks, so on a
// phone they cover the poster's caption band. Until someone starts the reel,
// the player shows its own play button instead, over the middle of the
// frame, which holds no text that must be read. The server-rendered page
// keeps the controls, so the player works without JavaScript; they go once
// the page is hydrated.
const hydrated = ref(false);
const started = ref(false);
/** Pause playback and discard any queued chapter seek when changing films. */
function selectEdition(value: "tour" | "overview") {
  if (value === edition.value) return;
  player.value?.pause();
  pendingSeek = undefined;
  position.value = 0;
  started.value = false;
  edition.value = value;
}
/** Start a chapter, deferring the seek until metadata is available if needed. */
function seek(seconds: number) {
  const video = player.value;
  if (!video) return;
  position.value = seconds;
  pendingSeek = seconds;
  play();
}
/** Apply the chapter seek queued before this source loaded its metadata. */
function loaded() {
  if (pendingSeek === undefined || !player.value) return;
  player.value.currentTime = pendingSeek;
  pendingSeek = undefined;
}
/** Start native playback and move keyboard focus from the overlay to the video. */
function play() {
  started.value = true;
  const video = player.value;
  if (!video) return;
  if (video.readyState > 0) loaded();
  // A failed start leaves the controls up to show it.
  video.play().catch(() => {});
  // The button is gone; keep keyboard focus on the player.
  void nextTick(() => video.focus({ preventScroll: true }));
}

function linkChapter(id: string, start: number) {
  window.history.replaceState(
    window.history.state,
    "",
    withBase(chapterUrl(id, edition.value === "overview")),
  );
  if (started.value) seek(start);
  else {
    position.value = start;
    pendingSeek = start;
  }
  player.value?.scrollIntoView({ block: "center" });
}

// "Watch video tour" links here (/#showreel). The router scrolls; focus moves
// to the play button, so Enter or Space starts the reel.
function focusOnArrival() {
  if (location.hash !== "#showreel" || started.value) return;
  const params = new URLSearchParams(location.search);
  const id = params.get("chapter");
  if (id) {
    if (params.get("edition") === "overview" && showreel?.overview)
      selectEdition("overview");
    const chapter = chapters.value.find((c) => c.id === id);
    if (chapter) {
      position.value = chapter.start;
      pendingSeek = chapter.start;
    }
  }
  void nextTick(() => button.value?.focus({ preventScroll: true }));
}

onMounted(async () => {
  hydrated.value = true;
  focusOnArrival();
  window.addEventListener("hashchange", focusOnArrival);
  const video120 = showreel?.video120;
  if (!video120 || !navigator.mediaCapabilities) return;
  try {
    const { smooth, powerEfficient } =
      await navigator.mediaCapabilities.decodingInfo({
        type: "file",
        video: {
          // H.264 High at level 5.1, as the renderer encodes it.
          contentType: 'video/mp4; codecs="avc1.640033"',
          width: 1920,
          height: 1080,
          framerate: 120,
          bitrate: video120.bitrate,
        },
      });
    // Someone who already pressed play keeps the file that is playing.
    const idle =
      player.value?.paused &&
      player.value.readyState === HTMLMediaElement.HAVE_NOTHING;
    if (smooth && powerEfficient && idle) highFrameRate.value = video120.src;
  } catch {
    // Older browsers reject the query; they keep the 60 fps file.
  }
});
onUnmounted(() => window.removeEventListener("hashchange", focusOnArrival));
</script>

<template>
  <section
    v-if="showreel"
    id="showreel"
    class="home-showreel"
    aria-labelledby="showreel-title"
  >
    <h2 id="showreel-title" class="sr-only">Showreel</h2>
    <nav
      v-if="showreel.overview"
      class="home-showreel-editions"
      aria-label="Video length"
    >
      <button
        type="button"
        :aria-pressed="edition === 'overview'"
        @click="selectEdition('overview')"
      >
        Quick overview <span>{{ clock(showreel.overview.seconds) }}</span>
      </button>
      <button
        type="button"
        :aria-pressed="edition === 'tour'"
        @click="selectEdition('tour')"
      >
        Full tour <span>{{ clock(showreel.seconds) }}</span>
      </button>
    </nav>
    <figure>
      <div class="home-showreel-stage">
        <!-- No autoplay, and nothing downloads until someone presses play. -->
        <video
          ref="player"
          :src="withBase(src)"
          :poster="withBase(showreel.poster)"
          width="1920"
          height="1080"
          :controls="!hydrated || started"
          playsinline
          preload="none"
          :aria-label="`mise ${edition === 'overview' ? 'overview' : 'tour'}, ${length}. Terminal output recorded from real runs. Chapters are listed below.`"
          @play="started = true"
          @loadedmetadata="loaded"
          @timeupdate="updatePosition"
        >
          <!-- Generated from the reel's acts; see showreel/timeline.ts. -->
          <track
            kind="chapters"
            srclang="en"
            label="Chapters"
            :src="withBase(chosen?.track ?? showreel.track)"
            default
          />
        </video>
        <!-- The whole frame is the target; the glyph sits in its middle. -->
        <button
          v-if="hydrated && !started"
          ref="button"
          type="button"
          class="home-showreel-play"
          :aria-label="`Play the mise showreel (${length}) from ${current?.label}`"
          @click="play"
        >
          <svg viewBox="0 0 64 64" aria-hidden="true">
            <circle cx="32" cy="32" r="30" />
            <path d="M26 20.5v23L44.5 32z" />
          </svg>
        </button>
        <span
          v-if="!started"
          class="home-showreel-runtime"
          aria-hidden="true"
          >{{
            current?.start ? `Play ${current.label} · ${current.at}` : runtime
          }}</span
        >
      </div>
      <nav class="home-showreel-chapters" aria-label="Jump to a chapter">
        <button
          v-for="c in chapters"
          :key="c.id"
          type="button"
          :aria-current="current?.id === c.id ? 'time' : undefined"
          @click="seek(c.start)"
          :aria-label="`Play ${c.label}, at ${spoken(c.start) || 'the beginning'}`"
        >
          <span>{{ c.at }}</span> {{ c.label }}
        </button>
      </nav>
      <div class="now" v-if="current">
        <strong>{{ current.at }} · {{ current.label }}</strong>
        <a v-if="current.guide" :href="guideUrl(current.guide.page)"
          >{{ current.guide.title }} →</a
        >
        <p v-if="started && current.text">{{ current.text }}</p>
      </div>
      <details class="transcript">
        <summary>
          Read the
          {{ edition === "overview" ? "overview" : "full tour" }} transcript
        </summary>
        <ol aria-label="Showreel chapters">
          <li
            v-for="c in chapters"
            :key="c.id"
            :aria-current="current?.id === c.id ? 'time' : undefined"
          >
            <button
              type="button"
              @click="
                seek(c.start);
                player?.scrollIntoView({ block: 'center' });
              "
            >
              ▶ {{ c.at }} · {{ c.label }}
            </button>
            <p>{{ c.text }}</p>
            <a v-if="c.guide" :href="guideUrl(c.guide.page)"
              >{{ c.guide.title }} →</a
            >
            <a
              :href="withBase(chapterUrl(c.id, edition === 'overview'))"
              :aria-label="'Link to ' + c.label"
              @click.prevent="linkChapter(c.id, c.start)"
              >Chapter link</a
            >
          </li>
        </ol>
      </details>
    </figure>
  </section>
</template>

<style scoped>
/* Two buttons side by side at every width: on a phone they share the row
   rather than wrapping the selected one onto a line of its own. Inside a
   button the runtime may drop under the label where the row is too narrow
   for both (a 320 px phone has 272 px between the gutters). */
.home-showreel-editions {
  display: flex;
  gap: 8px;
  margin-bottom: 18px;
}
.home-showreel-editions button {
  flex: 1 1 0;
  min-width: 0;
  min-height: 44px;
  padding: 10px 12px;
  border: 1px solid var(--vp-c-border);
  border-radius: 8px;
  font-weight: 600;
  line-height: 1.3;
}
@media (min-width: 641px) {
  .home-showreel-editions button {
    flex: 0 0 auto;
    padding: 10px 16px;
  }
}
.home-showreel-editions button[aria-pressed="true"] {
  background: var(--vp-c-brand-soft);
  border-color: var(--vp-c-brand-1);
}
.home-showreel-editions span {
  margin-left: 8px;
  color: var(--vp-c-text-2);
  font-size: 13px;
}
.home-showreel-chapters {
  display: flex;
  flex-wrap: wrap;
  gap: 8px 18px;
  margin-top: 20px;
}
/* Each chapter a 44 px touch target, on one line. */
.home-showreel-chapters button {
  color: var(--vp-c-text-1);
  font-size: 14px;
  min-height: 44px;
  padding: 6px 0;
  text-align: left;
  white-space: nowrap;
}
.home-showreel-chapters button span {
  color: var(--vp-c-brand-1);
  margin-right: 4px;
  font-variant-numeric: tabular-nums;
}
.home-showreel-runtime {
  position: absolute;
  right: 16px;
  top: 16px;
  padding: 4px 10px;
  color: #f4eee3;
  background: #211d21;
  border-radius: 6px;
  font-size: 14px;
  font-weight: 600;
  pointer-events: none;
}
.home-showreel-editions button:focus-visible,
.home-showreel-chapters button:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: 4px;
}
.home-showreel-editions button:hover,
.home-showreel-chapters button:hover {
  color: var(--vp-c-brand-1);
}

/* Under the hero's guide links, as wide as the landing page below it
   (.landing-page and .hero-guides: 1160 px, with 24 px gutters on narrower
   screens). */
.home-showreel {
  max-width: 1208px;
  margin: 0 auto;
  padding: 48px 24px 0;
}
figure {
  margin: 0;
}
/* The reel is one dark stage in both site themes, so the element's
   own background is the stage's colour (bible.ts PALETTE.bg): no white or
   page-coloured box shows before the poster paints. */
video {
  display: block;
  width: 100%;
  height: auto;
  aspect-ratio: 16 / 9;
  background: #171417;
  border: 1px solid var(--vp-c-border);
  border-radius: 10px;
  box-shadow:
    0 20px 48px -28px #31152266,
    6px 6px 0 var(--vp-c-bg-soft);
}
/* On the dark page the stage sits one step below the page, so the shadow
   goes deeper and the border does the separating. */
.dark video {
  box-shadow:
    0 30px 80px -40px #000,
    6px 6px 0 var(--vp-c-bg-soft);
}
video:focus-visible,
.home-showreel-play:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: 4px;
}
.home-showreel-stage {
  position: relative;
}
/* Covers the video exactly, so a click anywhere on the poster plays it. */
.home-showreel-play {
  position: absolute;
  inset: 0;
  display: grid;
  place-items: center;
  border-radius: 10px;
  cursor: pointer;
}
/* Drawn in the reel's own colours (night, paper, and the tools pink as the
   site's dark brand), since it sits on the stage in both site themes. 10% of
   the frame's width (44 to 96 px) keeps it in the frame's middle, clear of
   the caption band below. */
.home-showreel-play svg {
  width: clamp(44px, 10%, 96px);
  height: auto;
  filter: drop-shadow(0 6px 18px rgb(0 0 0 / 45%));
  transition: transform 0.15s ease;
}
.home-showreel-play circle {
  fill: rgb(17 14 17 / 62%);
  stroke: #f4eee3;
  stroke-width: 2.5;
  transition:
    fill 0.15s ease,
    stroke 0.15s ease;
}
.home-showreel-play path {
  fill: #f4eee3;
}
.home-showreel-play:hover svg {
  transform: scale(1.06);
}
.home-showreel-play:hover circle,
.home-showreel-play:focus-visible circle {
  fill: rgb(17 14 17 / 82%);
  stroke: #ed9fbc;
}
@media (prefers-reduced-motion: reduce) {
  .home-showreel-play svg,
  .home-showreel-play circle {
    transition: none;
  }
  .home-showreel-play:hover svg {
    transform: none;
  }
}
.sr-only {
  border: 0;
  clip: rect(0 0 0 0);
  clip-path: inset(50%);
  height: 1px;
  margin: -1px;
  overflow: hidden;
  padding: 0;
  position: absolute;
  white-space: nowrap;
  width: 1px;
}
@media (max-width: 960px) {
  .home-showreel {
    padding-top: 40px;
  }
}
@media (max-width: 640px) {
  .home-showreel {
    padding-top: 32px;
  }
  video {
    border-radius: 8px;
    box-shadow:
      0 16px 36px -24px #31152266,
      4px 4px 0 var(--vp-c-bg-soft);
  }
  .home-showreel-play {
    border-radius: 8px;
  }
}

.now {
  display: flex;
  flex-wrap: wrap;
  gap: 6px 18px;
  justify-content: space-between;
  align-items: center;
  margin-top: 16px;
  padding: 14px 18px;
  border-radius: 10px;
  background: var(--vp-c-bg-soft);
  font-size: 15px;
}
.now p {
  flex-basis: 100%;
  line-height: 1.6;
}
.now a,
.transcript a,
.transcript button {
  color: var(--vp-c-brand-1);
  font-weight: 600;
}
.now a:hover,
.transcript a:hover,
.transcript button:hover {
  text-decoration: underline;
}
.transcript {
  font-size: 15px;
  line-height: 1.65;
  margin-top: 16px;
}
.transcript summary {
  cursor: pointer;
  font-weight: 600;
}
.transcript li {
  padding: 14px 18px;
  border-left: 3px solid var(--vp-c-divider);
  margin-top: 12px;
}
.transcript p {
  margin: 6px 0;
}
.transcript a {
  margin-right: 18px;
  font-size: 14px;
}
.transcript li[aria-current],
.home-showreel-chapters button[aria-current] {
  background: var(--vp-c-brand-soft);
  border-color: var(--vp-c-brand-1);
}
</style>
