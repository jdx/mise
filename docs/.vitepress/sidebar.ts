import { type Command, commands } from "./cli_commands.ts";

// Shared between the VitePress config and the llms.txt generator
// (docs/.vitepress/llms.ts), so both describe the same set of pages.
export type SidebarItem = {
  text: string;
  link?: string;
  collapsed?: boolean;
  items?: SidebarItem[];
};

export const sidebar: SidebarItem[] = [
  {
    text: "Learn",
    items: [
      { text: "Choose a starting point", link: "/learn/" },
      { text: "Set up your project", link: "/learn/setup" },
      { text: "Starter projects", link: "/learn/starters" },
      { text: "Join a project", link: "/learn/join" },
      { text: "Fix a failing checkout", link: "/learn/first-failure" },
      { text: "Switch to mise", link: "/learn/migrate" },
    ],
  },
  {
    text: "Build a project",
    items: [
      { text: "1. Run a tool", link: "/learn/run" },
      { text: "2. Choose a runtime", link: "/learn/runtime" },
      { text: "3. Load variables", link: "/learn/env" },
      { text: "4. Write tasks", link: "/learn/tasks" },
      { text: "5. Share the project", link: "/learn/team" },
      { text: "6. Run in CI", link: "/learn/ci" },
      { text: "7. Lock and upgrade", link: "/learn/lock" },
      { text: "8. Add a second project", link: "/learn/monorepo" },
      { text: "9. Set up a machine", link: "/learn/machine" },
    ],
  },
  {
    text: "Setup",
    items: [
      { text: "Getting started", link: "/getting-started" },
      { text: "Installing mise", link: "/installing-mise" },
      { text: "Shell setup", link: "/shell-setup" },
      { text: "Existing projects", link: "/walkthrough" },
    ],
  },
  {
    text: "Guides",
    items: [
      { text: "Find a guide", link: "/guides/" },
      {
        text: "Automated update PRs (experimental)",
        link: "/dev-tools/upgrade-prs",
        collapsed: true,
        items: [
          {
            text: "Update groups and release age",
            link: "/dev-tools/update-groups",
          },
          {
            text: "Automate review and fixes",
            link: "/dev-tools/update-automation",
          },
          {
            text: "Migrate from Renovate or Dependabot",
            link: "/dev-tools/update-migration",
          },
        ],
      },

      { text: "Editors and IDEs", link: "/ide-integration" },
      { text: "Continuous integration", link: "/continuous-integration" },
      { text: "Docker", link: "/mise-cookbook/docker" },
      {
        text: "Coding agents",
        link: "/agents",
        collapsed: true,
        items: [
          { text: "Agent shell setup", link: "/agents/shells" },
          { text: "The bundled mise skill", link: "/agents/skill" },
          { text: "Sandbox setup and worktrees", link: "/agents/sandbox" },
        ],
      },
      { text: "AI assistants (MCP)", link: "/mcp" },
    ],
  },
  {
    text: "Cookbook",
    collapsed: true,
    items: [
      { text: "Cookbook overview", link: "/mise-cookbook/" },
      { text: "Everyday workflows", link: "/mise-cookbook/workflows" },
      { text: "Services and worktrees", link: "/mise-cookbook/services" },
      { text: "Team automation", link: "/mise-cookbook/team" },
      { text: "Tips and tricks", link: "/tips-and-tricks" },
      { text: "Bazel", link: "/mise-cookbook/bazel" },
      { text: "C++ and CMake", link: "/mise-cookbook/cpp" },
      { text: "Neovim", link: "/mise-cookbook/neovim" },
      { text: "Node.js", link: "/mise-cookbook/nodejs" },
      { text: "Python", link: "/mise-cookbook/python" },
      { text: "Ruby on Rails", link: "/mise-cookbook/ruby" },
      { text: "Project scaffolding tasks", link: "/mise-cookbook/presets" },
      { text: "Terraform and OpenTofu", link: "/mise-cookbook/terraform" },
    ],
  },
  {
    text: "Languages",
    collapsed: true,
    items: [
      { text: "Core tools overview", link: "/core-tools" },
      { text: "Bun", link: "/lang/bun" },
      { text: "Deno", link: "/lang/deno" },
      { text: ".NET", link: "/lang/dotnet" },
      { text: "Elixir", link: "/lang/elixir" },
      { text: "Erlang", link: "/lang/erlang" },
      { text: "Go", link: "/lang/go" },
      { text: "Java", link: "/lang/java" },
      { text: "Node.js", link: "/lang/node" },
      { text: "Python", link: "/lang/python" },
      { text: "Ruby", link: "/lang/ruby" },
      { text: "Rust", link: "/lang/rust" },
      { text: "Swift", link: "/lang/swift" },
      { text: "Zig", link: "/lang/zig" },
    ],
  },
  {
    text: "Dev tools",
    collapsed: true,
    items: [
      { text: "Overview", link: "/dev-tools/" },
      {
        text: "Version requests and version files",
        link: "/dev-tools/versions",
      },
      { text: "Tool options", link: "/dev-tools/tool-options" },
    ],
  },
  {
    text: "Managing tools",
    collapsed: true,
    items: [
      { text: "Shims", link: "/dev-tools/shims" },
      { text: "Tool aliases", link: "/dev-tools/aliases" },
      { text: "Tool stubs", link: "/dev-tools/tool-stubs" },
      { text: "Agent skills", link: "/dev-tools/skills" },
      { text: "Self-updating tools", link: "/dev-tools/self-updating-tools" },
      {
        text: "Lockfile (mise.lock)",
        link: "/dev-tools/mise-lock",
        collapsed: true,
        items: [
          { text: "Review an update", link: "/dev-tools/review-lock" },
          { text: "Use lockfiles in CI", link: "/dev-tools/lock-ci" },
          { text: "Verify installed tools", link: "/dev-tools/verify-tools" },
          {
            text: "mise.lock reference",
            link: "/dev-tools/mise-lock-reference",
          },
        ],
      },
      { text: "Git provider tokens", link: "/dev-tools/github-tokens" },
      { text: "System installs", link: "/dev-tools/system-installs" },
      { text: "OCI images (experimental)", link: "/dev-tools/mise-oci" },
      {
        text: "Identity install layout (experimental)",
        link: "/dev-tools/install-layout",
      },
      { text: "Migrating from asdf", link: "/dev-tools/comparison-to-asdf" },
    ],
  },
  {
    text: "Environments",
    collapsed: true,
    items: [
      { text: "Environment variables", link: "/environments/" },
      {
        text: "Secrets",
        link: "/environments/secrets/",
        collapsed: true,
        items: [
          { text: "fnox (experimental)", link: "/environments/secrets/fnox" },
          { text: "SOPS files", link: "/environments/secrets/sops" },
          {
            text: "age values (experimental)",
            link: "/environments/secrets/age",
          },
        ],
      },
      { text: "Shell aliases", link: "/shell-aliases" },
      { text: "Hooks", link: "/hooks" },
      { text: "Migrating from direnv", link: "/direnv" },
    ],
  },
  {
    text: "Tasks",
    collapsed: true,
    items: [
      { text: "Overview", link: "/tasks/" },
      { text: "Task dependency fields", link: "/tasks/dependency-order" },
      { text: "Skip unchanged work", link: "/tasks/incremental-builds" },
      { text: "Limit concurrent tasks", link: "/tasks/resource-locks" },
      { text: "TOML tasks", link: "/tasks/toml-tasks" },
      { text: "File tasks", link: "/tasks/file-tasks" },
      { text: "Task arguments", link: "/tasks/task-arguments" },
      {
        text: "Running tasks",
        link: "/tasks/running-tasks",
        collapsed: true,
        items: [
          { text: "Select and split CI work", link: "/tasks/ci" },
          { text: "Test another Git revision", link: "/tasks/revisions" },
        ],
      },
      { text: "Task discovery and precedence", link: "/tasks/task-discovery" },
      { text: "Dependencies and execution order", link: "/tasks/architecture" },
      { text: "Web app and API", link: "/tasks/web-api" },
      { text: "Task templates", link: "/tasks/templates" },
      { text: "Built-in shell (experimental)", link: "/tasks/builtin-shell" },
      { text: "Matrix runs (experimental)", link: "/tasks/matrix" },
      {
        text: "Task caching",
        link: "/tasks/caching",
        collapsed: true,
        items: [
          { text: "Remote task cache", link: "/tasks/remote-cache" },
          {
            text: "Remote cache protocol",
            link: "/tasks/remote-cache-protocol",
          },
        ],
      },
      { text: "Remote task execution", link: "/tasks/remote-execution" },
      {
        text: "Monorepo tasks",
        link: "/tasks/monorepo",
        collapsed: true,
        items: [
          {
            text: "Which packages will run?",
            link: "/tasks/workspace-example",
          },
          {
            text: "Workspace project graph",
            link: "/tasks/workspace-graph",
          },
        ],
      },
      { text: "Project dependencies (experimental)", link: "/dev-tools/deps" },
      { text: "OpenTelemetry (experimental)", link: "/tasks/opentelemetry" },
    ],
  },
  {
    text: "Daemons (experimental)",
    collapsed: true,
    items: [
      { text: "Overview", link: "/daemons" },
      {
        text: "Set up a development stack",
        link: "/daemons/development-stack",
      },
      { text: "Service presets", link: "/daemons/presets" },
      { text: "Container daemons", link: "/daemons/containers" },
      { text: "Ports, URLs, and worktrees", link: "/daemons/worktrees" },
      { text: "Share daemons across projects", link: "/daemons/sharing" },
      { text: "Data and cleanup", link: "/daemons/data" },
    ],
  },
  {
    text: "Bootstrap",
    collapsed: true,
    items: [
      { text: "Overview", link: "/bootstrap" },
      { text: "Set up a machine", link: "/bootstrap/setup" },
      {
        text: "Bootstrap from a repository",
        link: "/bootstrap/from-repository",
      },
      { text: "Machine modules", link: "/bootstrap/modules" },
      {
        text: "Remote hosts",
        link: "/bootstrap/remote",
        collapsed: true,
        items: [
          {
            text: "Provision a remote host",
            link: "/bootstrap/remote-provisioning",
          },
          {
            text: "Roll out to several hosts",
            link: "/bootstrap/remote-fleet",
          },
          { text: "GitHub relay (mise ssh)", link: "/bootstrap/github-relay" },
        ],
      },
      { text: "Pull mode", link: "/bootstrap/pull" },
      {
        text: "Packages",
        link: "/bootstrap/packages/",
        collapsed: true,
        items: [
          { text: "apk", link: "/bootstrap/packages/apk" },
          { text: "apt", link: "/bootstrap/packages/apt" },
          { text: "aur", link: "/bootstrap/packages/aur" },
          { text: "brew", link: "/bootstrap/packages/brew" },
          { text: "brew-cask", link: "/bootstrap/packages/brew-cask" },
          { text: "choco", link: "/bootstrap/packages/choco" },
          { text: "dnf", link: "/bootstrap/packages/dnf" },
          { text: "flatpak", link: "/bootstrap/packages/flatpak" },
          { text: "macos-app", link: "/bootstrap/packages/macos-app" },
          { text: "macports", link: "/bootstrap/packages/macports" },
          { text: "mas", link: "/bootstrap/packages/mas" },
          { text: "nix", link: "/bootstrap/packages/nix" },
          { text: "pacman", link: "/bootstrap/packages/pacman" },
          { text: "scoop", link: "/bootstrap/packages/scoop" },
          { text: "snap", link: "/bootstrap/packages/snap" },
          {
            text: "windows-capability",
            link: "/bootstrap/packages/windows-capability",
          },
          { text: "winget", link: "/bootstrap/packages/winget" },
          { text: "zypper", link: "/bootstrap/packages/zypper" },
          {
            text: "Package manager plugins",
            link: "/bootstrap/packages/plugins",
          },
        ],
      },
      {
        text: "Host setup",
        items: [
          { text: "Hostname and timezone", link: "/bootstrap/host" },
          {
            text: "Windows environment variables",
            link: "/bootstrap/windows-environment",
          },
          { text: "Linux users and groups", link: "/bootstrap/accounts" },
          {
            text: "Tools for other accounts",
            link: "/bootstrap/account-tools",
          },
          { text: "System files and directories", link: "/bootstrap/files" },
          { text: "SSH keys and agents", link: "/bootstrap/ssh" },
          { text: "Secret inputs", link: "/bootstrap/secrets" },
          { text: "Services", link: "/bootstrap/services" },
          { text: "Host firewall", link: "/bootstrap/firewall" },
          { text: "Docker Compose projects", link: "/bootstrap/compose" },
          { text: "Repeated entries", link: "/bootstrap/repeat" },
        ],
      },
      {
        text: "Your environment",
        items: [
          { text: "Git repositories", link: "/bootstrap/repos" },
          { text: "Git configuration", link: "/bootstrap/git-config" },
          {
            text: "Shell activation and login shell",
            link: "/bootstrap/shell",
          },
        ],
      },
      {
        text: "Platform-specific",
        items: [
          {
            text: "Xcode Command Line Tools",
            link: "/bootstrap/command-line-tools",
          },
          { text: "macOS defaults", link: "/bootstrap/macos-defaults" },
          {
            text: "macOS power and host checks",
            link: "/bootstrap/macos-host",
          },
          { text: "macOS LaunchAgents", link: "/bootstrap/launchd" },
          { text: "systemd user units", link: "/bootstrap/systemd" },
          {
            text: "Bootstrap settings plugins",
            link: "/bootstrap/settings-plugins",
          },
        ],
      },
    ],
  },
  {
    text: "Dotfiles",
    collapsed: true,
    items: [
      { text: "Overview", link: "/dotfiles" },
      {
        text: "Managed files",
        link: "/dotfiles/managed",
        collapsed: true,
        items: [
          { text: "Templates and file contents", link: "/dotfiles/content" },
          { text: "Directories and target paths", link: "/dotfiles/targets" },
          { text: "Permissions and removal", link: "/dotfiles/lifecycle" },
        ],
      },
      { text: "Groups", link: "/dotfiles/groups" },
      { text: "Edit part of a file", link: "/dotfiles/edits" },
      {
        text: "History",
        link: "/dotfiles/history",
        collapsed: true,
        items: [
          {
            text: "Keep an edit on a second machine",
            link: "/dotfiles/second-machine",
          },
          { text: "Sync across machines", link: "/dotfiles/sync" },
          { text: "Encrypted files", link: "/dotfiles/encryption" },
        ],
      },
      { text: "Dotfiles reference", link: "/dotfiles/reference" },
    ],
  },
  {
    text: "Plugins",
    collapsed: true,
    items: [
      { text: "Plugins", link: "/plugins" },
      {
        text: "Writing plugins",
        items: [
          { text: "Tool plugins", link: "/tool-plugin-development" },
          { text: "Backend plugins", link: "/backend-plugin-development" },
          { text: "Environment plugins", link: "/env-plugin-development" },
          {
            text: "Package manager plugins",
            link: "/package-plugin-development",
          },
          {
            text: "Settings plugins (experimental)",
            link: "/settings-plugin-development",
          },
          {
            text: "Service plugins (experimental)",
            link: "/service-plugin-development",
          },
          { text: "Plugin Lua reference", link: "/plugin-lua-modules" },
          { text: "Publishing plugins", link: "/plugin-publishing" },
        ],
      },
      { text: "asdf plugins (legacy)", link: "/asdf-legacy-plugins" },
    ],
  },
  {
    text: "Concepts",
    items: [
      { text: "How mise works", link: "/concepts/" },
      { text: "Which value does my task see?", link: "/concepts/task-values" },
      { text: "Explore a project", link: "/concepts/explore" },
      { text: "mise.toml playground", link: "/configuration/playground" },
    ],
  },
  {
    text: "Configuration",
    collapsed: true,
    items: [
      { text: "mise.toml", link: "/configuration" },

      { text: "Language server", link: "/lsp" },
      { text: "Config environments", link: "/configuration/environments" },
      { text: "Config variables", link: "/configuration/vars" },
      { text: "Tera templates", link: "/templates" },

      { text: "Directories", link: "/directories" },
      { text: "Caches", link: "/cache-behavior" },
      { text: "URL replacements", link: "/url-replacements" },
      {
        text: "Project diagnostics",
        link: "/configuration/project-diagnostics",
      },
    ],
  },
  {
    text: "Security",
    collapsed: true,
    items: [
      {
        text: "Security overview",
        link: "/security",
        collapsed: true,
        items: [
          { text: "Verify downloads", link: "/security/verification" },
          { text: "Inventory project tools", link: "/security/inventory" },
          { text: "Delay new releases", link: "/security/release-age" },
        ],
      },
      { text: "Paranoid mode", link: "/paranoid" },
      { text: "Sandboxing", link: "/sandboxing" },
    ],
  },
  {
    text: "Reference",
    items: [
      { text: "Reference index", link: "/reference/" },

      { text: "mise.toml keys", link: "/configuration/reference" },
      { text: "Settings", link: "/configuration/settings" },
      {
        text: "MISE_* variables",
        link: "/configuration/environment-variables",
      },
      { text: "Task configuration", link: "/tasks/task-configuration" },
      { text: "Tool registry", link: "/registry" },
      {
        text: "Backends",
        link: "/dev-tools/backends/",
        collapsed: true,
        items: [
          { text: "aqua", link: "/dev-tools/backends/aqua" },
          { text: "asdf (legacy)", link: "/dev-tools/backends/asdf" },
          { text: "cargo", link: "/dev-tools/backends/cargo" },
          { text: "conda", link: "/dev-tools/backends/conda" },
          { text: "dotnet", link: "/dev-tools/backends/dotnet" },
          { text: "forgejo", link: "/dev-tools/backends/forgejo" },
          { text: "gem", link: "/dev-tools/backends/gem" },
          { text: "github", link: "/dev-tools/backends/github" },
          { text: "gitlab", link: "/dev-tools/backends/gitlab" },
          { text: "go", link: "/dev-tools/backends/go" },
          { text: "http", link: "/dev-tools/backends/http" },
          { text: "nix (experimental)", link: "/dev-tools/backends/nix" },
          { text: "npm", link: "/dev-tools/backends/npm" },
          {
            text: "packslip",
            link: "/dev-tools/backends/packslip",
            collapsed: true,
            items: [
              {
                text: "Verification and policy",
                link: "/dev-tools/packslip-verification",
              },
              {
                text: "Man pages, completions, and skills",
                link: "/dev-tools/packslip-resources",
              },
            ],
          },
          { text: "pypi", link: "/dev-tools/backends/pypi" },
          { text: "s3", link: "/dev-tools/backends/s3" },
          { text: "spinel (experimental)", link: "/dev-tools/backends/spinel" },
          { text: "spm", link: "/dev-tools/backends/spm" },
          { text: "Migrate off ubi", link: "/dev-tools/backends/ubi" },
          { text: "vfox", link: "/dev-tools/backends/vfox" },
        ],
      },
    ],
  },
  {
    text: "CLI reference",
    collapsed: true,
    items: [{ text: "CLI overview", link: "/cli/" }, ...cliReference(commands)],
  },
  {
    text: "About",
    collapsed: true,
    items: [
      { text: "About mise", link: "/about" },
      { text: "Releases", link: "/releases" },
      { text: "Contact", link: "/contact" },
      { text: "Demo", link: "/demo" },
      { text: "mise run: the song", link: "/mise-en-place" },
      { text: "External resources", link: "/external-resources" },
    ],
  },
  {
    text: "Contributing",
    collapsed: true,
    items: [
      { text: "Contributing", link: "/contributing" },
      { text: "Adding tools to the registry", link: "/contributing/registry" },
      { text: "Codebase architecture", link: "/architecture" },
      { text: "Packaging mise", link: "/packaging" },
    ],
  },
  {
    text: "Troubleshoot",
    items: [
      { text: "Guided diagnosis", link: "/diagnose" },
      { text: "Troubleshooting", link: "/troubleshooting" },
      { text: "Error messages", link: "/errors" },
      { text: "FAQ", link: "/faq" },
      { text: "Glossary", link: "/glossary" },
    ],
  },
];

function cliReference(
  commands: { [key: string]: Command },
  parent: string[] = [],
): SidebarItem[] {
  return Object.keys(commands)
    .map((name) => [name, commands[name]] as [string, Command])
    .filter(([_name, command]) => command.hide !== true)
    .map(([name, command]) => {
      const path = [...parent, name];
      const item: SidebarItem = {
        text: `mise ${path.join(" ")}`,
        link: `/cli/${path.join("/")}`,
      };
      if (command.subcommands) {
        item.collapsed = true;
        item.items = cliReference(command.subcommands, path);
      }
      return item;
    });
}
