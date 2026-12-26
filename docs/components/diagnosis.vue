<script setup lang="ts">
import { computed, ref } from "vue";
type Step = {
  question: string;
  command?: string;
  choices?: Record<string, string>;
  link?: string;
};
const steps: Record<string, Step> = {
  start: {
    question: "What went wrong?",
    choices: {
      "Wrong or missing Node version": "selection",
      "Install failed": "install",
      "Task missing or failing": "task",
    },
  },
  selection: {
    question: "Does the Node row show the expected request and source?",
    command: "mise ls --current",
    choices: {
      Yes: "exec",
      "Wrong file or no row": "config",
      "Marked missing": "missing",
    },
  },
  config: {
    question:
      "Inspect the loaded files. Check the directory, local overrides and whether version files are enabled.",
    command: "mise config",
    link: "/concepts/explore.html",
  },
  missing: {
    question:
      "Install the selected tools after reviewing the project, then recheck the Node row.",
    command: "mise install",
    link: "/errors.html#missing",
  },
  exec: {
    question: "Does Node print the expected version through mise?",
    command: "mise exec -- node --version",
    choices: { Yes: "direct", No: "binary", "Install error": "install" },
  },
  binary: {
    question:
      "Check which installation supplies node. Compare that path to the version and source in the listing.",
    command: "mise which node",
    link: "/troubleshooting.html#the-wrong-version-of-a-tool-is-being-used",
  },
  direct: {
    question: "Does the same version run directly?",
    command: "node --version",
    choices: {
      No: "shell",
      "Yes, only the editor fails": "editor",
      "Yes, only CI fails": "ci",
      "Yes, it works now": "done",
    },
  },
  shell: {
    question:
      "Check what your shell runs, including aliases. Compare it with the PATH mise builds.",
    command:
      "# Bash, Zsh or Fish\ntype -a node\n# PowerShell\nGet-Command node -All\n# Compare with mise\nmise doctor path --full",
    link: "#activation",
  },
  editor: {
    question:
      "Check the interpreter path and restart the editor after changing PATH.",
    link: "/ide-integration.html",
  },
  ci: {
    question:
      "Inspect the worker's current directory and use mise exec or mise run in the job.",
    link: "/continuous-integration.html",
  },
  done: {
    question:
      "Both commands agree. Repeat this check from the directory where the problem first occurred.",
    link: "/troubleshooting.html",
  },
  install: {
    question: "Which error appears first?",
    choices: {
      "Missing lock entry": "lock",
      "401 or 403": "http",
      "Checksum mismatch": "checksum",
      Other: "log",
    },
  },
  lock: {
    question:
      "Check the platform and version in mise.lock before regenerating it.",
    link: "/errors.html#not-in-lockfile",
  },
  http: {
    question:
      "Check the download host, rate limits and credentials. Keep tokens out of logs.",
    link: "/dev-tools/github-tokens.html",
  },
  checksum: {
    question:
      "Stop the install and verify the artifact source before trusting any new checksum.",
    link: "/errors.html#checksum-mismatch",
  },
  log: {
    question:
      "Look for the first installer error in the verbose output. Review logs locally before sharing.",
    command: "mise install --verbose",
    link: "/errors.html#failed-to-install",
  },
  task: {
    question: "Is the task listed in this project?",
    command: "mise tasks ls",
    choices: {
      "Yes, it fails": "failure",
      "Only under another name": "monorepo",
      No: "discovery",
    },
  },
  failure: {
    question:
      "Inspect the task's command and dependencies. Substitute your task name for test.",
    command: "mise tasks info test",
    link: "/errors.html#command-failed",
  },
  monorepo: {
    question: "Look for a qualified //path:task name and run it from the root.",
    command: "mise tasks --all",
    link: "/tasks/monorepo.html",
  },
  discovery: {
    question: "Check which config files loaded and where the task is defined.",
    command: "mise config",
    link: "/errors.html#task-not-found",
  },
};
const history = ref(["start"]);
const step = computed(() => steps[history.value.at(-1)!]);
</script>
<template>
  <section class="diagnosis" aria-live="polite">
    <strong>{{ step.question }}</strong>
    <code v-if="step.command">{{ step.command }}</code>
    <div class="choices">
      <button
        v-for="(next, label) in step.choices"
        :key="label"
        type="button"
        @click="history.push(next)"
      >
        {{ label }} →
      </button>
      <a v-if="step.link" :href="step.link">See detailed steps →</a>
    </div>
    <div v-if="history.length > 1" class="controls">
      <button type="button" @click="history.pop()">← Back</button>
      <button type="button" @click="history = ['start']">Start over</button>
    </div>
  </section>
</template>
<style scoped>
.diagnosis {
  background: var(--vp-c-bg-soft);
  border-radius: 12px;
  padding: 20px;
}
code {
  display: block;
  white-space: pre-wrap;
  margin-top: 12px;
  padding: 10px;
  background: var(--vp-c-bg);
}
.choices,
.controls {
  margin-top: 16px;
  display: flex;
  flex-wrap: wrap;
  gap: 10px;
}
button {
  color: var(--vp-c-brand-1);
  font-weight: 600;
  font-size: 14px;
  text-align: left;
}
.choices button {
  border: 1px solid var(--vp-c-divider);
  padding: 10px 14px;
  background: var(--vp-c-bg);
  border-radius: 8px;
}
.choices button:hover {
  border-color: currentColor;
}
.controls {
  justify-content: space-between;
}
</style>
