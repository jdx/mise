export const runtimes = [
  { name: "Node.js", tool: "node", version: "24", check: "node --version" },
  {
    name: "Python",
    tool: "python",
    version: "3.14",
    check: "python --version",
  },
  { name: "Go", tool: "go", version: "1.25", check: "go version" },
  { name: "Rust", tool: "rust", version: "1.92.0", check: "rustc --version" },
];

export const shells = {
  Bash: {
    profile: "~/.bashrc",
    activate: 'eval "$(~/.local/bin/mise activate bash)"',
  },
  Zsh: {
    profile: "${ZDOTDIR:-$HOME}/.zshrc",
    activate: 'eval "$(~/.local/bin/mise activate zsh)"',
  },
  Fish: {
    profile: "~/.config/fish/config.fish",
    activate: "~/.local/bin/mise activate fish | source",
  },
  PowerShell: {
    profile: "$PROFILE.CurrentUserAllHosts",
    activate: "(&mise activate pwsh) | Out-String | Invoke-Expression",
  },
};
export type Shell = keyof typeof shells;
export const platforms = {
  macOS: ["Zsh", "Bash", "Fish"],
  Linux: ["Bash", "Zsh", "Fish"],
  Windows: ["PowerShell"],
} satisfies Record<string, Shell[]>;

export function projectConfig(tools: string[]) {
  const chosen = runtimes.filter((r) => tools.includes(r.tool));
  if (!chosen.length) return "";
  const versions = chosen.map((r) => `${r.tool} = "${r.version}"`);
  const checks = chosen.map((r) => `  "${r.check}",`);
  return [
    "[tools]",
    ...versions,
    "",
    "[tasks.versions]",
    "run = [",
    ...checks,
    "]",
    "",
  ].join("\n");
}
