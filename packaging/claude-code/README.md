# Claude Code plugin

`mise` is installed from the marketplace in
`docs/public/claude-code/marketplace.json`, which the docs site serves at
<https://mise.jdx.dev/claude-code/marketplace.json>. Claude Code then fetches
only the `mise` directory next to this file, from the `main` branch. For users,
see <https://mise.jdx.dev/agents/shells.html#claude-code-plugin>.

`.claude-plugin/marketplace.json` at the root of the repository is a copy of
that file. Claude Code and claude.ai read it when someone adds `jdx/mise` as a
marketplace, which is how cloud sessions get the plugin. It is not a symlink,
because a raw GitHub address returns a symlink's target path instead of the
file. Change both files together; the e2e test fails when they differ.

- A change reaches users only when `version` in `plugin.json` goes up, so raise
  it with every change to the plugin. CI fails a pull request that forgets,
  except when only the plugin's `README.md` changed.
- Merging publishes a plugin change. A marketplace change reaches people
  who added `jdx/mise` on merge, but waits for the next release on the docs site.
- Keep instructions about mise out of the plugin. They belong in `skills/mise`,
  which is built into mise and matches the version the user runs.
- The directory follows the
  [plugin directory's checklist](https://claude.com/docs/plugins/pre-submission-checklist).
  A reviewer has to read any variable, command substitution or second file in
  the hook script, so keep it to what is there.
- The directory notes that the hook is one line of text instead of `command` and
  `args`. Leave it: with `args`, Claude Code starts `sh` without a shell, and a
  default Git for Windows install has no `sh.exe` on `PATH`. Claude Code before
  2.1.139 ignores `args` and would run `sh` alone.

`mise run test:e2e cli/test_claude_code_plugin` runs the hook and the skill's
command without Claude Code. To check the plugin itself:

```sh
claude plugin validate packaging/claude-code/mise --profile directory --strict
claude --plugin-dir packaging/claude-code/mise
```
