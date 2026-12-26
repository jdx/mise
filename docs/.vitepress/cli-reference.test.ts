import assert from "node:assert/strict";
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import {
  commandIndex,
  guideForCommand,
  labelConfigExamples,
  removeGeneratedConfigPage,
  replaceCommandIndex,
  rewriteSettingsLink,
  underHiddenCommand,
  withCommandDescription,
  type Command,
} from "./cli-reference.ts";

function command(usage: string, overrides: Partial<Command> = {}): Command {
  return {
    full_cmd: [],
    usage,
    hide: false,
    subcommands: {},
    ...overrides,
  };
}

test("generated descriptions use command help, escape YAML, and replace prior descriptions", () => {
  const cmd = command("use", {
    full_cmd: ["use"],
    help: 'Install tools: "use" them',
  });
  const page = "<!-- generated -->\n# mise use\n";
  const result = withCommandDescription(page, cmd);
  assert.ok(
    result.startsWith(
      '---\ndescription: "Install tools: \\"use\\" them"\n---\n\n',
    ),
  );
  assert.ok(result.endsWith(page));
  assert.equal(withCommandDescription(result, cmd), result);
  assert.match(
    withCommandDescription(page, command("")),
    /Explore mise commands/,
  );
  assert.throws(
    () => withCommandDescription(page, command("use", { full_cmd: ["use"] })),
    /CLI command use/,
  );
});

test("command index hides compatibility commands and includes uncategorized additions", () => {
  const root = command("", {
    subcommands: {
      use: command("use <TOOL>", { help: "Install and select tools" }),
      legacy: command("legacy", { hide: true }),
      future: command("future", { help: "A new command" }),
    },
  });
  const output = commandIndex(root);
  assert.ok(output.includes("### Install and inspect tools"));
  assert.ok(output.includes("### Other commands"));
  assert.ok(output.includes("/cli/future.html"));
  assert.ok(!output.includes("legacy"));
  assert.equal((output.match(/\/cli\/use.html/g) ?? []).length, 1);
});

test("replacing the command index preserves preceding and following sections", () => {
  const before = "# mise\n\n## Arguments\n\nTask arguments.\n\n";
  const after =
    "## Global Flags\n\nGlobal flags.\n\n## Examples\n\nmise --help\n";
  const old = "## Subcommands\n\n### Old group\n\n- old command\n\n";
  const index = commandIndex(
    command("", { subcommands: { use: command("use") } }),
  );
  assert.equal(
    replaceCommandIndex(before + old + after, index),
    before + index + "\n\n" + after,
  );
  assert.equal(replaceCommandIndex(before + old, index), before + index + "\n");
  assert.throws(
    () => replaceCommandIndex(before, index),
    /Missing Subcommands/,
  );
});

test("pages under a hidden command are left out", () => {
  const commands = new Map([
    ["bootstrap", { hide: false }],
    ["bootstrap dotfiles", { hide: true }],
    ["bootstrap dotfiles add", { hide: false }],
    ["dotfiles add", { hide: false }],
  ]);
  assert.ok(underHiddenCommand("bootstrap dotfiles add", commands));
  assert.ok(!underHiddenCommand("bootstrap dotfiles", commands));
  assert.ok(!underHiddenCommand("dotfiles add", commands));
  assert.ok(!underHiddenCommand("", commands));
});

test("replaces generated CLI configuration page and rewrites settings link", () => {
  const dir = mkdtempSync(join(tmpdir(), "mise-cli-ref-"));
  try {
    const configPage = join(dir, "configuration.md");
    writeFileSync(configPage, "# Configuration\n");
    assert.equal(removeGeneratedConfigPage(dir), true);
    assert.equal(existsSync(configPage), false);
    assert.equal(removeGeneratedConfigPage(dir), false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }

  const index = "## Configuration\n\n- [Settings](/cli/configuration.html)\n";
  assert.equal(
    rewriteSettingsLink(index),
    "## Configuration\n\n- [Settings](/configuration/settings.html)\n",
  );
});

test("maps guide links and categories for audit, lsp, nix, packages, status, and bootstrap subcommands", () => {
  assert.deepEqual(guideForCommand("bootstrap macos launchd-daemons apply"), [
    "LaunchDaemons",
    "/bootstrap/launchd.html#launchdaemons",
  ]);
  assert.deepEqual(guideForCommand("bootstrap ssh status"), [
    "SSH keys and agents",
    "/bootstrap/ssh.html",
  ]);
  assert.deepEqual(guideForCommand("bootstrap packages where"), [
    "Locate an installed formula",
    "/bootstrap/packages/brew.html#locate-an-installed-formula",
  ]);
  assert.deepEqual(guideForCommand("audit"), [
    "Security overview",
    "/security.html",
  ]);
  assert.deepEqual(guideForCommand("status"), [
    "What mise covers in a project",
    "/agents.html#mise-status",
  ]);
  assert.deepEqual(guideForCommand("packages add"), [
    "Configuration reference",
    "/configuration/reference.html",
  ]);
  assert.deepEqual(guideForCommand("nix build"), [
    "Run standalone flake commands",
    "/dev-tools/backends/nix.html#mise-nix-commands",
  ]);

  const root = command("", {
    subcommands: {
      audit: command("audit", { help: "Check vulnerabilities" }),
      lsp: command("lsp", { help: "Run language server" }),
      nix: command("nix", { help: "Manage flakes" }),
      packages: command("packages", { help: "Manage native libraries" }),
      status: command("status", { help: "Summarize project setup" }),
    },
  });
  const output = commandIndex(root);
  assert.ok(!output.includes("### Other commands"));
  assert.ok(output.includes("/cli/audit.html"));
  assert.ok(output.includes("/cli/lsp.html"));
  assert.ok(output.includes("/cli/nix.html"));
  assert.ok(output.includes("/cli/packages.html"));
  assert.ok(output.includes("/cli/status.html"));
});

test("label config examples while preserving CLI output and explicit languages", () => {
  const config = '```\n[tool_alias.node.versions]\nproject = "20"\n```';
  const output = "```\n[notice]\ninstall complete\n```";
  const explicit = config.replace("```", "```text");
  const page = [output, config, explicit].join("\n\n");
  const labeled = labelConfigExamples(page);
  assert.equal(
    labeled,
    [output, config.replace("```", "```toml"), explicit].join("\n\n"),
  );
  assert.equal(labelConfigExamples(labeled), labeled);
  const adjacent = output + '\n[tools]\nnode = "24"\n';
  assert.equal(labelConfigExamples(adjacent), adjacent);
  assert.equal(
    labelConfigExamples(config.replaceAll("\n", "\r\n")),
    config.replace("```", "```toml").replaceAll("\n", "\r\n"),
  );
});
