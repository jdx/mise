<script setup lang="ts">
import { computed, ref } from "vue";
import { runtimes } from "./setup-plan";
type Step = {
  question: string;
  command?: string;
  choices?: Record<string, string>;
  link?: string;
};

const choices = [
  ...runtimes,
  { name: "Ruby", check: "ruby --version" },
  { name: "Java", check: "java -version" },
  { name: "Bun", check: "bun --version" },
  { name: "Deno", check: "deno --version" },
];
const runtime = ref(choices[0]);
const steps = computed<Record<string, Step>>(() => {
  const { name, check } = runtime.value;
  const bin = check.split(" ")[0];
  return {
    start: {
      question: "What went wrong?",
      choices: {
        [`Wrong or missing ${name} version`]: "selection",
        "Unexpected config": "config",
        "Shell activation": "activation",
        "Only fails in CI": "ci",
        "Install failed": "install",
        "Task missing or failing": "task",
      },
    },
    selection: {
      question: `Does the ${name} row show the expected request and source?`,
      command: "mise ls --current",
      choices: {
        Yes: "exec",
        "Wrong file or no row": "config",
        "Marked missing": "missing",
      },
    },
    config: {
      question: "Which files does mise load from this directory?",
      command: "mise config",
      choices: {
        "Only a parent or global config": "directory",
        "An unexpected override": "override",
        "My version file is missing": "idiomatic",
        "The project is untrusted": "trust",
      },
    },
    directory: {
      question:
        "Change to the project directory and check again. In a monorepo, compare the root and the package where the command runs.",
      command: "mise ls --current",
      link: "/configuration.html",
    },
    override: {
      question:
        "Compare the source column with mise.local.toml and any environment-specific files. Check MISE_ENV and the -E flag before editing shared config.",
      command: "mise ls --current",
      link: "/concepts/explore.html",
    },
    idiomatic: {
      question:
        "Check whether your tool supports this file and whether it is enabled in your global settings.",
      command: "mise settings idiomatic_version_file_enable_tools",
      link: "/dev-tools/versions.html#idiomatic-version-files",
    },
    trust: {
      question:
        "Read the project configuration and its scripts before trusting the directory. Only proceed if you trust the source.",
      link: "/cli/trust.html",
    },
    missing: {
      question: `Install the selected tools after reviewing the project, then recheck the ${name} row.`,
      command: "mise install",
      link: "/errors.html#missing",
    },
    exec: {
      question: `Does ${name} print the expected version through mise?`,
      command: `mise exec -- ${check}`,
      choices: { Yes: "direct", No: "binary", "Install error": "install" },
    },
    binary: {
      question: `Check which installation supplies ${bin}. Compare that path to the version and source in the listing.`,
      command: `mise which ${bin}`,
      link: "/troubleshooting.html#the-wrong-version-of-a-tool-is-being-used",
    },
    direct: {
      question: "Does the same version run directly?",
      command: check,
      choices: {
        No: "activation",
        "Yes, only the editor fails": "editor",
        "Yes, only CI fails": "ci",
        "Yes, it works now": "done",
      },
    },
    activation: {
      question: "Does mise doctor report activation or shims in this shell?",
      command: "mise doctor",
      choices: {
        Yes: "shell",
        No: "profile",
        "Only my editor fails": "editor",
      },
    },
    profile: {
      question:
        "Add the activation line to the startup file for your shell and open a new terminal. Check again from the project directory.",
      command: "mise doctor",
      link: "/learn/setup.html",
    },
    shell: {
      question:
        "Check what your shell runs, including aliases. Compare it with the PATH mise builds.",
      command: `# Bash, Zsh or Fish\ntype -a ${bin}\n# PowerShell\nGet-Command ${bin} -All\n# Compare with mise\nmise doctor path --full`,
      link: "#activation",
    },
    editor: {
      question:
        "Check the interpreter path and restart the editor after changing PATH.",
      link: "/ide-integration.html",
    },
    ci: {
      question:
        "Run this after checkout in the failing step. What does the runner see?",
      command: "mise ls --current",
      choices: {
        "Wrong config or version": "config",
        "Tool missing": "ciInstall",
        "Locked install failed": "ciLock",
        "Correct version, wrong binary": "ciPath",
      },
    },
    ciLock: {
      question:
        "Check that the committed lockfile covers the runner's OS and architecture. Update it in a trusted checkout and review the diff.",
      command: "mise lock --check",
      link: "/dev-tools/lock-ci.html#checking-the-lockfile",
    },
    ciInstall: {
      question:
        "Install tools after checkout in the job's working directory. If the project commits a lockfile, use mise install --locked.",
      command: "mise install",
      link: "/continuous-integration.html",
    },
    ciPath: {
      question:
        "CI shells often skip startup files. Run the command through mise or use a task in the same working directory.",
      command: `mise exec -- ${check}`,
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
      question:
        "Look for a qualified //path:task name and run it from the root.",
      command: "mise tasks --all",
      link: "/tasks/monorepo.html",
    },
    discovery: {
      question:
        "Check which config files loaded and where the task is defined.",
      command: "mise config",
      link: "/errors.html#task-not-found",
    },
  };
});
const history = ref(["start"]);
const step = computed(() => steps.value[history.value.at(-1)!]);
</script>
<template>
  <section class="diagnosis" aria-live="polite">
    <label
      >Runtime
      <select v-model="runtime" @change="history = ['start']">
        <option v-for="r in choices" :value="r" :key="r.name">
          {{ r.name }}
        </option>
      </select>
    </label>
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
label {
  display: flex;
  align-items: center;
  gap: 12px;
  margin-bottom: 16px;
  font-size: 14px;
}
select {
  background: var(--vp-c-bg);
  color: inherit;
  border: 1px solid var(--vp-c-divider);
  padding: 6px 12px;
  border-radius: 6px;
  appearance: auto;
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
