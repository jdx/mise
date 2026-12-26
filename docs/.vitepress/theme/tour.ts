// Key links by chapter ID. The two edits have different timings.
export const guides: Record<
  string,
  { page: string; title: string; description?: string }
> = {
  mise: {
    page: "getting-started.md",
    title: "Get started",
    description:
      "The mise help screen opens. The title reads “mise-en-place — Dev tools, env vars, and tasks in one CLI”.",
  },
  versions: { page: "dev-tools/versions.md", title: "Select tool versions" },
  "dev-tools": { page: "dev-tools/index.md", title: "Install tools" },
  environments: {
    page: "environments/index.md",
    title: "Set environment variables",
  },
  tasks: { page: "tasks/index.md", title: "Write tasks" },
  dotfiles: { page: "dotfiles.md", title: "Manage dotfiles" },
  everywhere: { page: "dev-tools/mise-lock.md", title: "Lock tool versions" },
  "new-machine": { page: "bootstrap.md", title: "Bootstrap a machine" },
  install: {
    page: "installing-mise.md",
    title: "Install mise",
    description:
      "The closing screen shows the shell installer command, curl https://mise.run | sh. The installation guide also covers Windows and package managers.",
  },
};

export function chapterUrl(id: string, overview = false) {
  return (
    "/?chapter=" +
    encodeURIComponent(id) +
    (overview ? "&edition=overview" : "") +
    "#showreel"
  );
}
