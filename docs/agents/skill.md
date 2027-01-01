---
description: "Give an agent the command reference and guides that shipped with the installed mise binary."
---

# The bundled mise skill

Give an agent the command reference and guides that shipped with the installed mise binary.

## The mise skill {#mise-skill}

mise carries an agent skill named `mise` for the version that is running. Its
`SKILL.md` tells an agent to ask mise for the merged configuration instead of
parsing `mise.toml`, and lists the rules that are easy to guess wrong, such as
that a `[vars]` value is never a table of your own keys and that an unknown
section only warns. Next to it, `docs/` holds every page of this documentation
as Markdown, with an index and the
[`mise.toml` reference](/configuration/reference.html) as one file for each
section, so the agent can look up a key, a setting, or a command without a
network. The skill is compiled into the binary, so it matches your mise however
you installed it:

```sh
mise skills ls
```

```text
Skill  Tool  Version    Path
mise   mise  2026.12.9  ~/.local/share/mise/builtin-skills/mise
```

Link it under your home directory, where an agent finds it in every project:

```sh
mise skills sync --global
```

This links the skill into `~/.agents/skills`, into `~/.claude/skills` when only
that exists, or into the directories you
[chose](/dev-tools/skills.html#choose-a-skill-directory). To put it
in one project instead, name the directory: `mise skills sync --dir .agents/skills`.
A plain `mise skills sync` links only the skills of the project's own tools, as
it does for the skills of global tools. With
[`skills.auto_sync`](/configuration/settings.html#skills.auto_sync) on, mise
makes the home directory's link after the next install.

The link points at a directory mise rewrites in place, so it survives an
upgrade of mise. mise brings the files up to date the next time it lists skills
or installs a tool.

A skill named `mise` that [`[skills]`](/dev-tools/skills.html#declared-skills)
declares or an active tool ships is used in place of the built-in one. Set
[`skills.builtin`](/configuration/settings.html#skills.builtin) to `false` to
leave the built-in skill out.

### Use the agent plugin with automatic sync

If you installed the [mise plugin](/agents/shells.html) in Claude Code or
Codex, you may see both `mise:mise` from the plugin and `mise` from automatic
sync. Keep the plugin's lookup working while syncing other skills with this
global config:

```toml
[settings]
skills.auto_sync = true
skills.builtin_sync = false
```

This skips the bundled skill in **all** automatic sync directories. Keep the
default if another agent needs the link. The plugin can still find the skill
with `mise skills ls`, and `mise skills sync --global` still links it explicitly.
Existing links stay until you remove them or enable
[`skills.prune`](/configuration/settings.html#skills.prune) for an automatic
sync. Pruning also removes other stale links mise made.

### The skill in mise's releases {#mise-skill-packslip}

mise's [packslip](/dev-tools/backends/packslip.html) declares the same skill, as
a separate signed archive named `mise.skill.tar.gz` on the GitHub release.
Anything that reads the packslip can link the skill without running the binary
it came with.

That includes mise installing mise:

```toml [mise.toml]
[tools]
"packslip:github.com/jdx/mise" = "latest"
```

Where that tool is active, `mise skills ls` lists one `mise` skill, the
installed release's, under that tool. It describes that version, which need not
be the mise you are running. `skills.builtin = false` does not leave it out,
since it is the tool's. [`skills = false`](/dev-tools/skills.html#leave-out-a-tools-skills)
on the tool does, and the built-in skill is listed again. It is also what you
get with a release that has no `mise.skill.tar.gz`.

## Read the docs as Markdown {#docs-as-markdown}

An agent without the skill can read the same pages from the site. Every page
has a Markdown copy at its own address with `.md` in place of `.html`, such as
<https://mise.jdx.dev/configuration.md>, and a section's first page is its
`index.md`, such as <https://mise.jdx.dev/tasks/index.md>. The copies have no
scripts to run: settings and the `mise.toml` reference are written out in full.

- <https://mise.jdx.dev/llms.txt> lists the pages with a one-line description
  of each. The command pages are linked from the CLI overview it lists.
- <https://mise.jdx.dev/llms-full.txt> is every page in one file, about 4 MB.

The site describes the newest release. The skill describes the mise you have.

Return to [coding agents](/agents.html).
