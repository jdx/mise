# `skills` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

agent skills from a GitHub repository or a local directory, linked with `mise skills sync` and keyed by the name each is linked under.

- `skills.<key>` (`table`): A skill directory, in a GitHub, GitHub Enterprise or other git repository, or on this machine.
- `skills.<key>.source` (`string`): the repository that holds the skill, as `github:owner/repo` (`github:host/owner/repo` for a host in `github.enterprise_hosts`), or `git::<url>` for any repository git can clone, such as `git::ssh://git@host/org/repo.git`; or the skill's directory as `path:dir`, relative to the config root.
- `skills.<key>.path` (`string`): the skill's directory in the repository, the one that holds SKILL.md, or `.` for the repository's root; `skills/<name>` when omitted. A directory followed by `/*`, such as `skills/*`, declares every skill in it, each linked under its directory's name.
- `skills.<key>.ref` (`string`): a branch, tag or commit; the repository's default branch when omitted.
- `skills.<key>.version` (`string`): a release to follow instead of a `ref`: `latest`, or a version or version prefix such as `2`, matched against the repository's GitHub releases as for a `github:` tool.
- `skills.<key>.tool` (`string`): a tool of the same file's `[tools]`, written as it is there, such as `github:owner/repo`, whose version the skill follows instead of a `ref` or `version`: the skill comes from the release of that version, so it moves when the tool does.
- `skills.<key>.exclude` (`string[]`): globs, relative to the skill's directory, of files to leave out of the skill mise links, such as `scripts/**`; a glob that matches a directory leaves out everything in it. `SKILL.md` cannot be left out.
- `skills.<key>.patches` (`string[]`): patch files to apply, in order, to the skill mise fetched, relative to the config root; each is a unified diff such as `git diff` writes, with its paths relative to the skill's directory.
- `skills.<key>.frontmatter` (`table`): keys to set in the YAML frontmatter of the fetched skill's SKILL.md, after `patches`; a table merges into the table of the same name, and any other value replaces upstream's.
- `skills.<key>.frontmatter_remove` (`string[]`): keys to remove from the YAML frontmatter of the fetched skill's SKILL.md.
- `skills.<key>.dirs` (`string[]`): the directories `mise skills sync` links the skill into, from those of the `skills.dirs` setting (`skills.global_dirs` for a global skill); every one of them when omitted.
