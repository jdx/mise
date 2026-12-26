// Command families and the project sections they operate on. Keep the
// relationship in one place for navigation in either direction.
export const families: [string[], string[]][] = [
  [
    ["tools", "tool_config"],
    [
      "use",
      "install",
      "exec",
      "ls",
      "which",
      "where",
      "unuse",
      "uninstall",
      "upgrade",
      "lock",
      "outdated",
    ],
  ],
  [
    ["env", "env_file", "env_path", "dotenv"],
    ["env", "set", "unset"],
  ],
  [
    [
      "tasks",
      "task_config",
      "task_templates",
      "monorepo",
      "monorepo_root",
      "experimental_monorepo_root",
    ],
    ["run", "tasks"],
  ],
  [["settings"], ["settings"]],
  [["bootstrap"], ["bootstrap"]],
  [["shell_alias"], ["shell-alias"]],
  [["tool_alias", "alias"], ["tool-alias"]],
  [["plugins"], ["plugins"]],
  [["vars"], ["vars"]],
  [["secrets", "redactions"], ["secrets"]],
  [["dotfiles", "dotfile_groups", "history"], ["dotfiles"]],
  [
    [
      "daemons",
      "daemon_groups",
      "daemon_templates",
      "daemons_settings",
      "daemon_providers",
    ],
    ["daemons"],
  ],
  [["doctor"], ["doctor"]],
  [["deps"], ["deps"]],
  [["skills"], ["skills"]],
  [["packages"], ["packages"]],
  [["oci"], ["oci"]],
  [["flake"], ["nix"]],
  [["upgrade_prs"], ["upgrade"]],
  [["min_version"], ["version"]],
  [["include", "_"], ["config"]],
  [["hooks", "watch_files", "wrappers", "completions"], ["activate"]],
];

export function commandsFor(path: string) {
  const section = path.split(/[.\[]/)[0];
  return families.find(([keys]) => keys.includes(section))?.[1] ?? [];
}

export function sectionFor(page: string) {
  const family = page.match(/^cli\/([^/.]+)/)?.[1];
  return family && families.find(([, names]) => names.includes(family))?.[0][0];
}
