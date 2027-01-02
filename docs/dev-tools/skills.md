---
description: Manage agent skills from tools, Git repositories, npm packages, and local directories, and link them into your coding agents' skill directories.
socialDescription: Manage and link version-matched agent skills from tools, Git repos, npm packages, and local directories.
---

# Agent skills

A skill is a directory containing `SKILL.md` and supporting files. mise fetches
the skills a [packslip release](/dev-tools/packslip-resources.html) declares
when it installs the tool, and can also declare skills from Git repositories,
npm dependencies, and local directories under `[skills]`.

See the skills active in your project:

```sh
mise skills ls
mise skills ls --json
```

The list also has `mise`, [mise's own skill](/agents.html#mise-skill), which is
built into the binary and belongs to no tool. mise's releases
[declare that skill too](/agents/skill.html#mise-skill-packslip), so where mise is
installed as a tool, the release's copy is listed in its place.

Link active skills where your agent reads them:

```sh
mise skills sync --dir .agents/skills
```

These are symlinks into the active tool version's install directory (or mise's
skills store), not portable copies, so do not commit them; have each developer
run sync on their own machine. mise records the links it owns in
`.mise-skills.json` in the same directory. A link stays recorded while it points
where mise pointed it, and sync leaves any other link or file alone. If sync
reports that a link into mise's installs is not recorded, remove the link and
sync again.

Inside a git repository, sync lists those links and `.mise-skills.json` in the
repository's `.git/info/exclude`, in a block marked `mise skills` that it keeps
up to date. That file belongs to your clone alone, so nothing in the repository
changes and `git status` does not offer the links for commit. Outside a git
repository, and in a linked `git worktree` (which shares that file with every
other worktree), sync does not do this. Nor does it write anywhere but a `.git`
directory or a submodule's directory under `.git/modules`: a `.git` that is a
symbolic link or names another directory is left alone, and so is an
`info/exclude` that is a link.

The directory can also hold handwritten skills: mise leaves user-created
directories and unrelated links alone, reports any conflicting names as skipped,
and git still sees them. Run sync again after a version change to update the
links.

If the skipped skill is one [`[skills]` declares](#declared-skills), `mise skills sync`
links everything else, then exits with an error that lists the paths in the way.
Move them away and sync again. To use your own copy instead, remove the entry, or
[declare your copy](#local-skills) as its `path:` source. A
skill that comes with a tool only causes a warning, and so does any skipped skill
when `mise install` or `mise use` links skills through `skills.auto_sync`.

## Ignore generated skills in a linked Git worktree

Git shares `info/exclude` across all worktrees of a clone. A rule for a link in
one worktree can hide an untracked handwritten skill with the same name in
another. That's why `mise skills sync` leaves this file alone in linked
worktrees. If you sync the main checkout first, its rules already apply.

If `git status` shows the generated files, choose where to add your rules:

- For your clone, run `git rev-parse --git-path info/exclude` and edit the file
  it prints. Keep your rules outside any `mise skills` block that sync rewrites.
- To share the rules with the project, add them to the repository's root
  `.gitignore` and commit it.

For example, to ignore the `demo` link and the manifest while keeping other
skills visible, add these lines to the file you chose:

```gitignore
/.agents/skills/demo
/.agents/skills/.mise-skills.json
```

Adjust the directory and list each generated link by name.
If default sync also created `.claude/skills` as a symlink to `.agents/skills`,
you can add `/.claude/skills` too. Check your other worktrees first. That rule
also hides an untracked directory of handwritten skills at the same path.

## Choose a skill directory {#choose-a-skill-directory}

Without `--dir`, sync uses the [`skills.dir`](/configuration/settings.html#skills.dir)
setting under the nearest mise project root; `--dir` overrides it for one run.

Left unset, mise uses `.agents/skills` if it exists, then `.claude/skills` if it
exists. When neither exists it creates `.agents/skills`, the directory most
agents read, and makes `.claude/skills` a symlink to it for Claude Code. If you
prefer one location, symlink the other to it yourself and mise uses whichever
exists first. Set `skills.dir` to pin a directory.

`mise skills sync --global` uses the same setting under your home directory
instead. An absolute directory is used as written.

With no directory settings, global sync also creates the `~/.claude/skills`
symlink when `~/.agents/skills` already exists, for example after
`mise bootstrap` copies your dotfiles. It leaves any existing file, directory,
or symlink at `~/.claude/skills` alone. To keep your global skills separate,
set `skills.global_dirs = [".agents/skills"]` before the first global sync.
Changing this setting leaves existing links in place. Any project that later
writes to `~/.claude/skills` follows the link and shares its skills with
agents that read `~/.agents/skills`. A global sync can replace a project link
with a global skill of the same name, and `mise skills sync --global --prune`
can remove project links absent from the global configuration. If you replace the symlink with a real directory,
run default global sync again before opting out so Git sees your files.
Use `git -C ~/.claude check-ignore -v skills` to check for a leftover rule.

### Link into several directories {#link-into-several-directories}

Agents don't all read the same directory. List each one in
[`skills.dirs`](/configuration/settings.html#skills.dirs), which takes the place
of `skills.dir`:

```toml
[settings.skills]
# under the project root
dirs = [".agents/skills", ".claude/skills", ".github/skills", ".windsurf/skills"]
# under the home directory, for `mise skills sync --global` and `mise use -g`
global_dirs = [".agents/skills", ".claude/skills", ".copilot/skills", ".codeium/windsurf/skills"]
```

Every directory gets the same links, unless a declared skill
[names its own](#link-a-skill-into-only-some-directories), and `--prune` and the
git exclude block work in each. Without
[`skills.global_dirs`](/configuration/settings.html#skills.global_dirs), the
home directory uses the same list as a project. mise no longer visits a
directory you take off a list, so remove the links there yourself, or run
`mise skills sync --dir <dir> --prune` with the skills removed.

### Link a skill into only some directories {#link-a-skill-into-only-some-directories}

A skill that [`[skills]` declares](#declared-skills) can name the directories it
belongs in with `dirs`. This links `review` into both directories and `triage`
only into `.claude/skills`:

```toml
[settings]
experimental = true

[settings.skills]
dirs = [".agents/skills", ".claude/skills"]

[skills.review]
source = "github:example/team-skills"

[skills.triage]
source = "github:example/team-skills"
dirs = [".claude/skills"]
```

Each entry names one of the directories sync already links into: those of
`skills.dirs`, or `skills.global_dirs` for a skill the global config declares.
mise warns about one that is not among them and does not link the skill there. If
you add `dirs` to a skill that is already linked, `mise skills sync --prune`
removes the links mise made in the other directories. `mise skills sync --dir`
ignores `dirs` and links every skill into the directory you give it.

Skills that tools ship have no `dirs` and go into every directory. One with the
same name as a declared skill does not take its place in a directory `dirs`
leaves out.

## Keep project links up to date {#keep-project-links-up-to-date}

Add this to the project's `mise.toml`, or to your global config to apply it
everywhere:

```toml
[settings.skills]
dir = ".agents/skills"
auto_sync = true
prune = true
```

With `auto_sync`, mise syncs after `mise install`, after `mise use` changes a
version, and after `mise upgrade`. The project's directory gets the tools its
own config declares, and any tool a `MISE_<TOOL>_VERSION` variable selects.
Other tools only your global config declares are linked under your home
directory instead. `prune = true` removes links mise made for skills that are no
longer active; without it, stale links stay. To prune on one manual run:

```sh
mise skills sync --dir .agents/skills --prune
```

Automatic sync needs a mise project root, and changing directories does not
trigger it. Reload skills in your agent if it does not notice the change.

### In a monorepo {#auto-sync-monorepo}

[`mise install --monorepo`](/tasks/monorepo.html#tools) syncs the monorepo root
and every project in `[monorepo].config_roots`, whether or not a tool had to be
installed. Each one gets the links that `mise skills sync` makes when you run it
there:

- A project's directory takes the skills of its own config and of the configs
  above it, so a skill the root declares is linked in every project. The root's
  directory takes only the root's.
- Each project's own settings apply: `skills`, `lockfile`, `locked`, and which
  tools and backends are enabled. So does its `[tool_alias]`. One project can
  choose another `dir`, or stay out with `auto_sync = false`.
- Projects that share a directory, such as an absolute `skills.dir` or the one
  under your home directory, get the skills of all of them there. mise prunes it
  only if it can read every project and each has `prune` and `auto_sync` on, and
  removes only links that none of them wants. If two of them have different
  skills of one name, the first is linked and mise warns about the other. A
  skill in the first one's `[skills]` keeps its name even while it is missing. A
  project that stays out does not hold a name: another project's skill can
  replace the link it has there.
- A sync in one project alone knows only that project's skills. With pruning on,
  it removes the links of the others from a directory they share, and the next
  `mise install --monorepo` restores them.

## Leave out one tool's skills {#leave-out-a-tools-skills}

Installing a tool and handing its skills to your agent are separate choices. Set
`skills = false` on a tool to keep it while leaving its skills out:

```toml
[tools]
"packslip:github.com/jdx/hk" = { version = "latest", skills = false }
```

`mise skills sync` then links none of that tool's skills, and `mise skills ls`
does not list them or report them missing. Like other tool options, it can be
set for one platform only, under `platforms.<os>-<arch>`. The option belongs to
the config entry that sets it: a project that lists the tool again without it
gets the tool's skills in the project's directory. A `MISE_<TOOL>_VERSION`
variable selects another version and keeps the entry's options, so the tool's
skills stay unsynced.

Links sync already made stay until a sync with `--prune` (or
[`skills.prune`](/configuration/settings.html#skills.prune)) removes them. mise
still fetches the skills at install time, so setting the option back to `true`
needs only a sync, not a reinstall; turn off
[`skills.fetch`](/configuration/settings.html#skills.fetch) to stop fetching
skills for every tool.

## Skill settings {#choose-whether-to-fetch-or-generate-skills}

| Setting                                                                   | Default | Effect                                                             |
| ------------------------------------------------------------------------- | ------- | ------------------------------------------------------------------ |
| [`skills.fetch`](/configuration/settings.html#skills.fetch)               | `true`  | Fetch the skills tools and `[skills]` declare.                     |
| [`skills.dir`](/configuration/settings.html#skills.dir)                   | unset   | Choose the directory sync links into.                              |
| [`skills.dirs`](/configuration/settings.html#skills.dirs)                 | unset   | Link into several directories instead.                             |
| [`skills.global_dirs`](/configuration/settings.html#skills.global_dirs)   | unset   | Choose different directories under the home directory.             |
| [`skills.auto_sync`](/configuration/settings.html#skills.auto_sync)       | `false` | Sync after install, use, and upgrade within a mise project.        |
| [`skills.builtin_sync`](/configuration/settings.html#skills.builtin_sync) | `true`  | Include mise's own skill in automatic sync.                        |
| [`skills.prune`](/configuration/settings.html#skills.prune)               | `false` | Remove stale mise-owned links during sync.                         |
| [`packslip.exec`](/configuration/settings.html#packslip.exec)             | `false` | Run the installed tool to generate a resource during installation. |

A tool skill can come from the artifact, a separate signed asset, or the source
repository at the release commit, and fetching it does not run the tool. A
separate asset must match its signed digest, and so must each file of a
repository skill when the packslip lists them; a mismatch is a verification
failure, and files the packslip does not list are left out. A skill directory in the source repository may hold at most 1024
entries, files and subdirectories together, counting the symlinks and submodules
mise leaves out; a larger one is not fetched. A skill offered only as an `exec`
command is generated during installation when `packslip.exec` is on; that
command runs the newly installed executable under the
[limits for publisher commands](/dev-tools/packslip-resources.html#resource-selection-and-command-execution)
and must print `SKILL.md` content.

Turning off `skills.fetch` skips fetching from then on. It does not delete skills
already fetched or existing links; run sync with `--prune` to remove links to
skills that are no longer active.

## When a declared skill is not installed {#when-a-declared-skill-is-not-installed}

`mise skills ls` and `mise skills sync` name each skill a release declares that
is missing from the install, with the reason: `skills.fetch` is off, the skill
is generated by an `exec` command and `packslip.exec` is off, or the download
failed at install time.

When a skill cannot be downloaded because its host is unreachable or keeps
answering with a temporary error such as a 503, `mise install` keeps the tool,
warns, and exits successfully. Tools that depend on it are installed too. The
next `mise install` fetches the missing skill without reinstalling the tool. A
skill that is not found, or whose contents do not match the release's digest,
still fails the install.

If the tool comes from a shared install directory, that next `mise install` may
install a copy of its own instead. To complete the shared one, its owner runs
`mise install`.

## Skills from a repository or a directory {#declared-skills}

`[skills]` declares skills that no tool ships: a directory holding `SKILL.md` in
a GitHub repository, [another git repository](#git-skills), [an npm package your
project depends on](#node-modules-skills), or [on this machine](#local-skills).
It is experimental, so turn on
[`experimental`](/configuration/settings.html#experimental) first.

```toml
[settings]
experimental = true

[skills.web-design-guidelines]
source = "github:vercel-labs/agent-skills"
# the skill's directory; skills/<name> when omitted
path = "skills/web-design-guidelines"
# a branch, tag or commit; the default branch when omitted
ref = "main"
```

```sh
mise install       # fetch the skills mise does not hold yet
mise skills ls
mise skills sync
```

A repository that holds a single skill often keeps its `SKILL.md` at the root.
`path = "."` names the root, and the whole repository is the skill:

```toml
[skills.design-doc-mermaid]
source = "github:SpillwaveSolutions/design-doc-mermaid"
path = "."
```

The table's key is the name the skill is linked under. A skill in your project's
config links into the project, and one in your global config links under your
home directory, the same as tool skills with
[`skills.auto_sync`](#keep-project-links-up-to-date) or `mise skills sync`.
Where a tool ships a skill of the same name, the declared one is linked, and the
tool's is not linked in its place while the declared one cannot be fetched.

`mise install` without a tool argument fetches the skills. A skill that cannot
be fetched fails the command, after the tools and the other skills are
installed.

### GitHub Enterprise {#enterprise-skills}

A skill can come from a GitHub Enterprise host that you list in
[`github.enterprise_hosts`](/configuration/settings.html#github.enterprise_hosts).
List it in your global config, as mise ignores this setting in a project's:

```toml [~/.config/mise/config.toml]
[settings.github]
enterprise_hosts = ["github.mycompany.com"]
```

Then name the host before the repository, in `mise.toml`:

```toml
[skills.review]
source = "github:github.mycompany.com/my-org/my-repo"
path = "skills/review"
```

Or give `mise skills add` the URL, or the same `github:host/owner/repo`:

```sh
mise skills add https://github.mycompany.com/my-org/my-repo/tree/main/skills/review
```

mise reads the repository through `https://<host>/api/v3` (`https://api.<host>`
for a `*.ghe.com` host) with the
[token it resolves for the host](/dev-tools/github-tokens.html#github-enterprise).
`ref`, `version`, `exclude`, `patches` and `mise.lock` work as they do for
github.com. Anyone else who uses the config needs the host listed too.

### Other git repositories {#git-skills}

`git::<url>` takes a skill from any repository git can clone, such as one on
GitLab, Gitea or your own server, or a GitHub repository you only reach over
SSH:

```toml
[skills.review]
source = "git::ssh://git@git.example.com/my-org/my-repo.git"
path = "skills/review"
ref = "v1.2.0"
```

The URL is `ssh://`, `git@host:path`, `https://`, `http://` or `file://`. The
skill's directory and ref go in `path` and `ref`, as for GitHub.
`mise skills add` also takes them in the source, the way plugin sources are
written:

```sh
mise skills add "git::ssh://git@git.example.com/my-org/my-repo.git//skills/review?ref=v1.2.0"
```

git does the fetching, so it authenticates as it does anywhere else: your SSH
agent and configuration, or your credential helpers. mise never prompts for a
password, and a URL cannot hold one. `patches`, `mise.lock` and
`mise skills upgrade` work as they do for GitHub. `version` does not, since it
follows GitHub releases; pin a tag with `ref` instead. Files stored with Git LFS
are fetched as their pointer files.

### Adding a skill from a URL {#adding-skills}

`mise skills add` writes the entry from the URL of a skill's directory, or of
its `SKILL.md`, as the browser shows it:

```sh
mise skills add https://github.com/anthropics/skills/tree/main/skills/pdf
```

```toml
[skills.pdf]
source = "github:anthropics/skills"
ref = "main"
```

It also takes a repository followed by the directories to add, and writes to the
global config with `--global`:

```sh
mise skills add github:jdx/hk skills/hk-configure skills/hk-debug
mise skills add --global https://github.com/org/repo/tree/v1.2.0/skills/foo
```

A repository with no directories after it, or the URL of a `SKILL.md` at its
root, is the skill at the root. It is added under the repository's name with
`path = "."`:

```sh
mise skills add https://github.com/SpillwaveSolutions/design-doc-mermaid
```

#### Naming, refs, and target paths

- mise fetches each skill before writing the config, so a path without a
  `SKILL.md` leaves the config unchanged, and `mise.lock` records it as
  `mise install` would.
- The entry name defaults to the directory name (or the repository name for a
  root skill), and `--name` overrides it for a single skill. `path` is omitted
  when it is `skills/<name>`, and an existing entry with the same name is
  replaced.
- `--ref` sets `ref`. Because a URL does not mark where a branch name holding a
  `/` ends, mise tries the shortest branch name first; pass `--ref` to name it
  outright (required for the root of such a branch).
- `--path` into another directory runs as `--cd` there would: that project's
  settings apply, and the skill is locked and linked there. A directory that
  does not exist yet inherits its parent settings.

#### Adding every skill in a repository

`--all` adds every skill in a directory of the repository, which is `skills`
unless you name one:

```sh
mise skills add --all github:anthropics/skills
mise skills add --all github:org/repo plugins/foo/skills
mise skills add --all https://github.com/org/repo/tree/main/skills
```

It writes one entry for each direct child that holds a `SKILL.md`, all fetched
from the same commit. A skill whose name is already declared is left as it is,
`ref` and `patches` included, so running the command again adds only what the
repository has gained.

When you name no directory and `skills` holds no skill, mise searches the whole
repository, so you do not have to look up where a repository keeps its skills.
`--dry-run` shows what it finds without adding anything:

```sh
mise skills add --all --dry-run github:arktypeio/arktype
```

```text
Would add skill arktype to ~/src/app/mise.toml: source = "github:arktypeio/arktype", path = "ark/type/skills/arktype"
```

Repository-wide search limits:

- Directories whose name starts with a `.` (such as `.agents/skills`, which
  usually hold skills for working on the repository itself) and any `SKILL.md`
  nested inside another skill are skipped. Name such a directory explicitly to
  add its skills.
- If two skills share a directory name, mise adds none and lists both paths.
- The search uses one request to GitHub's git trees API; mise stops with an
  error on a repository too large for GitHub to list in one response.

### Removing a skill {#removing-skills}

`mise skills remove` (alias `rm`) deletes the `[skills.<name>]` entry from the
first config that declares it, or from the file `--global`, `--path` or `--env`
names, and leaves everything else in the file as it was:

```sh
mise skills remove pdf
mise skills remove --global review
```

How links and lockfile entries are cleaned up:

- Links go on the next `mise skills sync --prune`, or immediately when both
  `skills.auto_sync` and `skills.prune` are on.
- In [safe mode](/security.html#safe-mode) (`MISE_SAFE=1`), links are always
  left alone because a sync there cannot see the project's skills.
- Outside safe mode, prune with the same `MISE_ENV` as the removed skill's file,
  or links for skills declared only in another environment are pruned. For a
  removed global skill, run `mise skills sync --prune --global` first, then
  `mise skills sync --prune` in the project of the config `--path` named.
- A `--global` prune also removes links belonging to any project that shares a
  skill directory with the global config; run `mise skills sync` in each such
  project to restore them.
- The skill's `mise.lock` entry is dropped the next time `mise lock` runs,
  unless `lockfile_auto_prune` is off.
- A skill that a tool ships is not in `[skills]`; it goes away with the tool.

### Every skill of a directory {#skill-groups}

A `path` that ends in `/*` declares every skill in a directory, so that one
entry follows what the repository holds:

```toml
[skills.anthropics]
source = "github:anthropics/skills"
path = "skills/*"
ref = "main"
```

Each direct child of the directory that holds a `SKILL.md` is linked under its
directory's name. The key, `anthropics` here, only labels the entry.
`path = "*"` takes the skills at the repository's root.

The whole entry stands at one commit, and which skills it has comes with that
commit, so a skill the repository gains arrives only when the entry moves:
`mise skills upgrade` lists what it adds and removes, and `--dry-run` shows that
without changing anything. `mise.lock` records the entry under its label, with
the names of its skills, and each skill under its own name. Naming one of its
skills in `mise skills upgrade` moves the whole entry.

- A skill declared on its own wins over one of the same name from a directory,
  which is how to pin or patch one of them. A directory entry takes no
  `patches`, but its [`frontmatter`](#skill-frontmatter) changes apply to each
  of its skills.
- Two directory entries of one config file cannot hold a skill of the same name,
  unless one of the two is an [npm package's](#node-modules-skills): then
  `mise skills sync` links the skill of the entry written first and warns, so
  that updating a package cannot break `mise install`. Across files, the file
  that ranks higher wins, without a warning.
- `ref`, `version` and `exclude` work as for a single skill.
- Projects of a [monorepo](/tasks/monorepo.html) share a lockfile. Where several
  take the same directory with the same `ref` or `version`, they stand at one
  commit: `mise skills upgrade` in one moves it for all of them. That upgrade
  needs `[monorepo].config_roots`, so it can check the other projects first. A
  skill declared on its own with the same name, `source`, path, and `ref` or
  `version` as one of the directory's shares its lock entry: upgrade the
  directory entry to move both.

To write a separate entry for each skill instead, use
[`mise skills add --all`](#adding-skills).

### Following releases {#skill-releases}

A `ref` that names a tag stays on that tag. To move to newer releases, set
`version` instead:

```toml
[skills.hk-configure]
source = "github:jdx/hk"
version = "2"
```

`version` is `latest`, or a version or version prefix, and selects a GitHub
release as a [`github:`](/dev-tools/backends/github.html) tool's version does: a
leading `v` is left off the tag, and prereleases are skipped unless named in
full. As for a tool, a release whose version is exactly what you wrote wins over
longer ones: where `v2` is the only release whose version is `2`,
`version = "2"` stays on it, and of several such releases, such as `v2` and `2`,
the one listed newest wins. The release needs no assets, because mise reads the
skill from the source at its tag. A skill takes `ref` or `version`, not both.
Tags with no GitHub release, and other tag prefixes such as `cli-2.0.0`, need
`ref`.

`mise upgrade` and `mise skills upgrade` move a skill within its `version`. To
move to a newer release line, as `--bump` does for tools, add `--bump`: with
`version = "2.12"` and `v2.17.0` out, `mise upgrade --bump` (or
`mise skills upgrade --bump [NAME]`) writes `version = "2.17"`, keeping the
precision you wrote, and fetches that release. `mise outdated --bump` lists such
skills as `skill:<name>` with the new `version` in its `bump` column. Skills
declared with `ref`, and the skills of a directory entry's members, have no
`version` of their own to bump.

### Leaving files out {#excluding-skill-files}

`exclude` keeps some of a repository skill's files out of the skill mise links,
such as scripts you don't want an agent to run, or large references you don't
need:

```toml
[skills.pdf]
source = "github:anthropics/skills"
ref = "main"
exclude = ["scripts/**"]
```

Each entry is a glob matched against paths relative to the skill's directory,
with `/` between their parts. `*` stays within one name and `**` crosses
directories, so `*.md` matches the Markdown files at the top of the skill and
`**/*.md` matches all of them. A glob that matches a directory leaves out
everything in it. A glob that matches `SKILL.md` is an error, so write one such
as `refs/**/*.md` to leave out other Markdown files. On a directory entry
(`path = "skills/*"`) the globs apply to each of its skills. On a single skill,
mise warns when a glob matches nothing.

`exclude` limits which files are in the linked skill, not what its instructions
say: `SKILL.md` may still tell the agent to run a script that is not there. It
is not a sandbox either. The full skill stays in mise's data directory, which is
what `mise.lock` pins, and `mise skills sync` links a copy without the excluded
files. `mise skills ls --json` lists what was left out under `excluded`. After
you change `exclude`, run `mise install` and then `mise skills sync`.

`exclude` applies before [`patches`](#patching-skills), so a patch cannot change
a file that was left out.

### Patching a fetched skill {#patching-skills}

`patches` keeps a few local changes to a skill from a repository, such as a
narrower `description` so it activates less often, without forking it:

```toml
[skills.web-design-guidelines]
source = "github:vercel-labs/agent-skills"
ref = "main"
patches = ["patches/web-design-guidelines.patch"]
```

Each patch is a unified diff, applied in order. Its paths are relative to the
skill's directory, under the leading `a/` and `b/` that `git diff` writes, so
`a/SKILL.md` is the skill's `SKILL.md`. A patch file's path starts at the
[config root](/configuration.html#config-root), as a `path:` source's does. To
write one in a clone of the skill's repository, diff from inside the skill's
directory:

```sh
cd skills/web-design-guidelines
git diff --relative >~/src/my-project/patches/web-design-guidelines.patch
```

`diff -ruN original/ changed/` output works too, to change and add files;
without `-N`, `diff` only lists added files as `Only in` lines, and mise refuses
such a patch. A plain diff cannot tell deleting a file from emptying it, so to
delete one, use `git diff`. A patch cannot change binary files.

`mise install` applies the patches to a copy of the fetched skill, and that copy
is what `mise skills sync` links. `mise.lock` still pins the commit and the
digest of the files fetched; the patch files live beside your config, so review
them as you would the config. After you change a patch, run `mise install` again
to apply it.

When a patch no longer applies, the command fails and names the patch, the file
and the hunk. `mise skills upgrade` then leaves the skill at its current commit,
and `mise lock --bump` writes no lockfile, so you can update the patch for the
new upstream files and run it again.

### Changing frontmatter {#skill-frontmatter}

A skill's YAML frontmatter decides when and how an agent uses it, so it is often
all you want to change. `frontmatter` sets keys there, and `frontmatter_remove`
removes them, with no patch to keep up to date:

```toml
[skills.pdf]
source = "github:anthropics/skills"
frontmatter_remove = ["license"]

[skills.pdf.frontmatter]
disable-model-invocation = true
description = "Fill and merge PDF forms. Use only when asked about PDFs."
metadata = { owner = "me" }
```

A table merges into upstream's table of the same name, so `metadata.owner` is
added beside upstream's other `metadata` keys. Any other value replaces the one
upstream has, and keys you don't name stay as upstream wrote them. The body of
`SKILL.md` is never changed; use [`patches`](#patching-skills) for that. When an
entry has both, the patches are applied first.

mise does not check the keys, since they differ between agents. Every skill
directory links the same copy, so all your agents read the same frontmatter; a
key only one of them knows, such as Claude Code's `disable-model-invocation`, is
for the others to ignore.

On a [directory entry](#skill-groups) the changes apply to each of its skills. A
skill declared on its own takes its own entry's changes instead:

```toml
[skills.anthropics]
source = "github:anthropics/skills"
path = "skills/*"
frontmatter = { disable-model-invocation = true }
```

As with patches, `mise install` changes a copy of the fetched skill, and
`mise.lock` pins the files fetched. The command fails if `SKILL.md` has no
frontmatter, or has frontmatter that is not valid YAML, such as an unquoted
value containing `:`. Patch such a skill instead.

The skills of an [npm package](#node-modules-changes) take frontmatter changes
too, applied by `mise skills sync`.

A key you set or remove stays that way when upstream rewrites it, so your value
can fall out of date with the skill it describes. When `mise skills upgrade`,
`mise upgrade` or `mise lock` moves such a skill, mise compares upstream's
`SKILL.md` at the old and new commits and warns about each of those keys that
changed:

```text
mise WARN  skill pdf: upstream changed `description`, which `frontmatter` in ~/project/mise.toml overrides (1a2b3c4d5e6f -> 6f5e4d3c2b1a)
  was: "Fill PDF forms."
  now: "Fill, merge and sign PDF forms."
```

In a table that merges, only the keys you set are compared. The warning does not
stop the upgrade and is not repeated by a later run, and `--dry-run` and
`mise outdated` fetch nothing, so they do not show it.

### Local skills {#local-skills}

A `path:` source links a directory where it is, so a skill kept in your
repository reaches every [skill directory](#choose-a-skill-directory) without
being published first:

```toml
[settings]
experimental = true

[skills.release-notes]
source = "path:skills/release-notes"
```

The directory holds `SKILL.md`. A relative path starts at the
[config root](/configuration.html#config-root) of the file that declares it,
which for a project's `mise.toml` is the directory it is in, and for the global
config is your home directory. Absolute paths and a leading `~` work too. It
takes no `path`, `ref`, `version`, `exclude`, `patches` or `frontmatter`, and
`mise outdated` and `mise skills upgrade` leave it alone.

Name the directory itself: a source that goes through a link `mise skills sync`
made is refused, since a later sync may move or prune that link. As with a skill
that cannot be fetched, `mise install` fails when the directory cannot be used,
for instance when it holds no `SKILL.md`.

`mise install` looks at the directory after it has installed the tools and run
their hooks, so a tool that writes its own skill can do so in `postinstall`:

```toml
[settings]
experimental = true
skills.auto_sync = true

[tools."github:example/mytool"]
version = "latest"
postinstall = "mkdir -p ~/.local/share/mytool/skill && mytool skill > ~/.local/share/mytool/skill/SKILL.md"

[skills.mytool]
source = "path:~/.local/share/mytool/skill"
```

Nothing is fetched or locked: the link points at the directory, so an agent sees
your edits at once. Run `mise skills sync` after adding or renaming an entry. A
skill kept inside one of the skill directories, such as
`path:.agents/skills/release-notes`, stays as it is there and is linked into the
others.

### Sharing a set of skills between projects {#shared-skill-sets}

To use the same skills in several projects without making them global, declare
them in a file of their own:

```toml
# ~/.config/mise/skill-sets/web.toml
[skills]
html = { source = "path:~/.config/mise/skills/html" }
css = { source = "path:~/.config/mise/skills/css" }
```

Then [`include`](/configuration.html#include) that file in each project that
wants them, such as in its `mise.local.toml`:

```toml
include = ["~/.config/mise/skill-sets/web.toml"]
```

mise treats the skills as if the project's file declared them: `mise skills sync`
links them into the project, wherever the included file is, and `mise.lock`
records the fetched ones in the project.

- Write local sources in a shared file with `~` or as absolute paths. A relative
  `path:` or `patches` entry starts at the including project's config root, not at
  the included file.
- An entry in the including file replaces an included one of the same name, and a
  later `include` replaces an earlier one.
- After you remove a skill from the shared file, run `mise skills sync --prune` in
  each project to remove its link.
- mise does not edit included files. `mise skills remove` names the file to edit,
  and `mise skills upgrade --bump` leaves an included skill's `version` as it is.

### Skills from npm dependencies {#node-modules-skills}

Some npm packages ship skills beside their code. A `node_modules:` source links
them out of the package your project has installed, so the skill always matches
the version of the package you use:

```toml
[settings]
experimental = true

# node_modules/@acme/foo/skills/foo
[skills.foo]
source = "node_modules:@acme/foo"

# every skill in node_modules/@acme/toolkit/skills
[skills.toolkit]
source = "node_modules:@acme/toolkit"
path = "skills/*"
```

`path` is the skill's directory in the package, and means what it does for a
repository: `skills/<name>` when omitted, `.` for the package's root, and a
directory followed by `/*` for [every skill in it](#skill-groups). Only the
packages you name are looked at; mise does not search `node_modules` for others.

How mise resolves and tracks `node_modules:` skills:

- mise looks for the package in the `node_modules` of the
  [config root](/configuration.html#config-root), then in each parent directory
  up to the git repository root, so a workspace package finds dependencies
  hoisted to the workspace root. Workspace packages work as long as they are
  linked in `node_modules`. Yarn Plug'n'Play has no `node_modules`, so its
  packages are not found.
- Your package manager installs the package and pins its version. mise fetches
  nothing, writes nothing to `mise.lock`, and leaves it alone during
  `mise outdated` and `mise skills upgrade`.
- `ref`, `version`, `exclude`, and `patches` are not supported on
  `node_modules:` entries. [`frontmatter`](#node-modules-changes) is.

`mise install` can run before dependencies are installed: it continues without
the skill. Once your dependencies are in place, link the skills:

```sh
mise install
npm install
mise skills sync
```

`mise skills sync` names each skill whose package is not installed. To have npm
run sync after each install, add a script to `package.json` (everyone installing
dependencies then needs mise on `PATH`):

```json
{
  "scripts": {
    "prepare": "mise skills sync"
  }
}
```

Because the link leads through `node_modules`, it follows package upgrades
automatically. Run `mise skills sync` again when a package adds, renames, or
removes a skill. While the package is not installed or cannot be read, sync
keeps its existing links even with `--prune`, and no tool's skill takes their
names. That protection applies only in the directories the entry still links
into: `--prune` removes links in a directory that `dirs` no longer names.

#### Changing their frontmatter {#node-modules-changes}

[`frontmatter` and `frontmatter_remove`](#skill-frontmatter) work on a
`node_modules:` entry, for instance to narrow when an agent uses the skill:

```toml
[skills.foo]
source = "node_modules:@acme/foo"
frontmatter.description = "Use when running foo or changing its config."
```

mise leaves `node_modules` alone. `mise install` and `mise skills sync` copy the
skill into mise's data directory and change the copy, and the sync links that.
Entries without these keys keep the direct link.

- `mise skills ls` makes no copy. It warns when a sync has yet to make one.
- The copy does not follow the package by itself. Run `mise skills sync` after
  upgrading the package, or from the `prepare` script above, to link a copy of
  the new version.
- The copy holds the skill's directory only, without any `node_modules` in it. A
  script in the skill that reads other files of the package through a relative
  path does not find them there. A symlink in the skill is replaced by the file or
  directory it leads to, or left out with a warning when that is outside both the
  package and your project's repository. When the skill's own directory is outside
  both, mise reports the skill and does not link it.
- mise does not tell you when a new version of the package changes a key you
  override, as it does for a skill it upgrades itself.
- A skill whose frontmatter is missing or is not valid YAML is reported and not
  linked. `mise install` still succeeds. If an earlier sync linked the skill,
  agents go on using that link: `mise skills sync` warns about it, and
  `mise skills sync --prune` removes it.

### Locking declared skills {#locking-declared-skills}

A branch or tag can move, so [`mise.lock`](/dev-tools/mise-lock.html) pins each
declared skill to a commit and to a digest of the files mise fetched:

<!-- schema: skip -->

```toml
[[skills.web-design-guidelines]]
source = "github:vercel-labs/agent-skills"
path = "skills/web-design-guidelines"
ref = "main"
commit = "<the commit main named>"
checksum = "blake3:<digest of the files>"
```

```sh
mise lock            # lock tools and skills
mise lock --global   # the skills of your global config
mise lock --check    # fail if a declared skill is not locked as configured
mise lock --bump     # move every tool and skill to the newest its config allows
```

For a skill with `version`, the entry also records the `version` and the `tag`
of the release it selected.

`mise install` also adds skills to a lockfile that exists, and creates one for a
project that sets [`lockfile = true`](/dev-tools/mise-lock.html#enabling-lockfiles).
With an entry, mise fetches that commit and fails the install if the files do
not match the digest. For a public github.com repository, mise first asks
[mise-versions](/configuration/settings.html#use_versions_host) for the locked
skill in one request, and uses the answer only if it matches the digest.
Otherwise it fetches the files from GitHub. An entry stands while the config's
`source`, `path`, `ref` and `version` stay as they were; after a change the skill
is locked afresh. With [`locked`](/dev-tools/lock-ci.html#strict-lockfile-mode), a declared skill
with no entry is an error.
[`locked_scopes`](/dev-tools/lock-ci.html#locking-selected-scopes) applies to
skills by the config that declares them, and a directory that sets
[`tool_config.locked`](/dev-tools/lock-ci.html#locking-one-configuration-root)
needs an entry for each of its skills.

Every project that uses a skill at one commit links the same copy in mise's data
directory, so mise makes its files read-only (on Linux and macOS). If they are
changed anyway, mise no longer treats the copy as the skill: `mise skills ls`
reports it as missing, and the next `mise install` fetches the commit again. It
moves the changed files to `.<name>.edited-<n>` beside the new copy and prints
that path. To change a skill and still take upstream updates, use
[`patches`](#patching-skills); to keep your own version of it, copy it into your
project as an ordinary directory and remove its `[skills]` entry.

A lockfile that records a skill has `lockfile_version = 6`. Older mise releases
cannot read it, so update everyone who shares the file first. A lockfile in an
earlier format than 5 needs `mise lock --upgrade` before it can record skills.

Without a lockfile, mise remembers the commit a branch, tag or version first
resolved to and keeps using it, with no network access, until you upgrade the
skill or its `ref`, `version` or `path` changes. Another machine resolves the
branch for itself.

### Upgrading declared skills {#upgrading-declared-skills}

```sh
mise upgrade                       # tools and skills
mise skills upgrade                # every declared skill
mise skills upgrade --dry-run      # name the commits it would move between
mise skills upgrade web-design-guidelines
mise outdated                      # tools and skills that would move
```

[`mise outdated`](/cli/outdated.html) without a tool argument lists each skill
an upgrade would move as `skill:<name>`, with release tags for a skill that has
`version` and short commits otherwise. Where the project and the global config
both declare a name that would move, `--json` keys the global one
`skill:<name>:global`.

How upgrades behave:

- An upgrade resolves each skill's `ref` or `version` again, fetches the commit
  it names, and records it in `mise.lock`. A `ref` that is a full commit SHA
  never moves.
- `mise upgrade` that names tools, or uses `--interactive` or `--vulnerable`,
  leaves skills alone.
- Links follow with [`skills.auto_sync`](#keep-project-links-up-to-date);
  otherwise run `mise skills sync`, with `--global` for the global config's
  skills. A skill that cannot be upgraded fails the command after the others
  have moved.
- [`locked`](/dev-tools/lock-ci.html#strict-lockfile-mode) keeps skills where
  they are. [`tool_config.locked`](/dev-tools/lock-ci.html#locking-one-configuration-root)
  holds back installs and lets upgrades move them when a lockfile records the
  move.
- `mise lock --bump` moves skills in `mise.lock` without linking them, which is
  how Renovate's lockfile maintenance upgrades them. Renovate runs mise in
  [safe mode](/security.html#safe-mode), where `mise lock` still pins a
  project's skills from GitHub. Because `[skills]` is experimental and safe mode
  ignores project `[settings]`, set `MISE_EXPERIMENTAL=1` in Renovate's
  environment (such as `customEnvVariables` in a self-hosted Renovate).

#### Release age and security

[`minimum_release_age`](/security/release-age.html#minimum-release-age) (24 hours by
default) holds back new releases for `version` by publish date, and new commits
of a branch or the default branch by committer date:

- A release named in full is taken whatever its age, and an upgrade never leaves
  the release you have for an older one because yours is too new.
- For a branch, mise takes the newest commit that is old enough and never moves
  back past the commit you already have. It reads at most 1000 commits of
  history; a commit you have that is not among them no longer holds an upgrade
  back.
- A `ref` that names a tag or a commit SHA is taken as it is. Pass
  `--minimum-release-age 0s` to take the newest now, or list `github:owner/repo`
  in [`minimum_release_age_excludes`](/configuration/settings.html#minimum_release_age_excludes).

A skill is instructions, and often scripts, that your coding agent acts on, so
read what you declare. mise downloads files and links them; it runs nothing from
a skill:

- Symbolic links and submodules are left out, downloaded files are not marked
  executable, and a skill directory may hold at most 1024 entries, with fewer
  than 1000 in any one directory.
- Private repositories use your [GitHub token](/dev-tools/github-tokens.html).
- [Safe mode](/security.html#safe-mode) ignores a project's `[skills]`, except
  that `mise lock` still pins those from GitHub.
- The `config` category of [paranoid mode](/paranoid.html#config) requires `ref`
  to be a full commit SHA.

## Troubleshooting

| Symptom                       | Next step                                                                                                                                                                      |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| No skills listed              | Check `mise skills ls`, the active version, and whether its manifest declares skills. Check `skills.fetch`; an exec-only skill also needs `packslip.exec` during installation. |
| A skill link is skipped       | Inspect the conflicting path; mise does not touch user-owned files and directories.                                                                                            |
| Links point to an old version | Run `mise skills sync`, or enable `skills.auto_sync` for future installs.                                                                                                      |

For every flag, see [`mise skills ls`](/cli/skills/ls.html),
[`mise skills sync`](/cli/skills/sync.html),
[`mise skills add`](/cli/skills/add.html),
[`mise skills remove`](/cli/skills/remove.html), and
[`mise skills upgrade`](/cli/skills/upgrade.html). For packslip man pages and
shell completions, see
[Man pages, completions, and skills](/dev-tools/packslip-resources.html).
