import { parse } from "smol-toml";

function entries(value: unknown) {
  return value && typeof value === "object" && !Array.isArray(value)
    ? Object.entries(value as Record<string, unknown>)
    : [];
}

// Never evaluate a template or run a command from an example or shared URL.
export function preview(text: string) {
  const config = parse(text);
  const tools = entries(config.tools).map(([name, request]) =>
    typeof request === "string"
      ? name + "@" + request
      : name + " (complex request)",
  );
  const variables = entries(config.env)
    .filter(
      ([key, value]) =>
        key !== "_" && ["string", "number", "boolean"].includes(typeof value),
    )
    .map(([key, value]) => key + "=" + value);
  const tasks = new Map(entries(config.tasks));
  return { tools, variables, tasks };
}

// Group each reachable task by its longest dependency chain. This describes
// potential concurrency, not a barrier between levels in the real scheduler.
export function graph(tasks: Map<string, unknown>, target: string) {
  const levels: string[][] = [];
  const depth = new Map<string, number>();
  const visiting = new Set<string>();
  const edges = new Map<string, string[]>();
  function visit(name: string): number {
    if (visiting.has(name)) {
      const path = [...visiting, name];
      throw new Error(
        "Dependency cycle · " + path.slice(path.indexOf(name)).join(" → "),
      );
    }
    if (!tasks.has(name)) throw new Error("No local task named " + name);
    if (depth.has(name)) return depth.get(name)!;
    if (visiting.size >= 100) throw new Error("Preview limited to 100 levels");
    visiting.add(name);
    const task = tasks.get(name);
    const fields = new Map(entries(task));
    if (
      fields.has("depends_post") ||
      fields.has("wait_for") ||
      fields.has("extends")
    )
      throw new Error("Preview supports simple depends lists only");
    const deps = fields.get("depends") ?? [];
    const list = typeof deps === "string" ? [deps] : deps;
    if (!Array.isArray(list) || !list.every((dep) => typeof dep === "string"))
      throw new Error("Preview requires named dependencies");
    // mise drops direct self-references before scheduling dependencies.
    const dependencies = [...new Set(list.filter((dep) => dep !== name))];
    let level = 0;
    for (const dep of dependencies) level = Math.max(level, visit(dep) + 1);
    visiting.delete(name);
    depth.set(name, level);
    edges.set(name, dependencies);
    (levels[level] ??= []).push(name);
    return level;
  }
  visit(target);
  return { levels, edges };
}

// Examples in the playground picker. The default stays in the Markdown page.
export const playgroundExamples = {
  "Python tests": `[tools]
python = "3.14"

[env]
PYTHONWARNINGS = "default"

[tasks.check]
depends = ["test", "syntax"]

[tasks.test]
run = "python -m unittest discover"

[tasks.syntax]
run = "python -m compileall -q ."
`,
  "Tool versions": `[tools]
node = "24"
go = "1.25"
rust = "1.92.0"

[tasks.versions]
run = [
  "node --version",
  "go version",
  "rustc --version",
]
`,
  "Dependency cycle": `# Remove either depends line to break the cycle.
[tasks.build]
depends = ["test"]
run = "echo Building"

[tasks.test]
depends = ["build"]
run = "echo Testing"
`,
  "Blank file": "",
};

function scripts(run: unknown) {
  if (run === undefined) return [];
  // Preserve the position of structured steps even though we only show shell text.
  return (Array.isArray(run) ? run : [run]).map((item): string | null =>
    typeof item === "string" ? item : null,
  );
}

// Show declared fields, without guessing which platform will run the task.
// An absent run_windows inherits run, while an empty list skips the task.
export function taskCommands(task: unknown) {
  const fields = new Map(entries(task));
  const run =
    typeof task === "string" || Array.isArray(task) ? task : fields.get("run");
  const file = fields.get("file");
  return {
    run: scripts(run),
    windows: fields.has("run_windows")
      ? scripts(fields.get("run_windows"))
      : undefined,
    file: typeof file === "string" ? file : undefined,
  };
}
