# Claude Code plugin

`mise` is installed from the marketplace in
`docs/public/claude-code/marketplace.json`, which the docs site serves at
<https://mise.jdx.dev/claude-code/marketplace.json>. Claude Code then fetches
only the `mise` directory next to this file, from the `main` branch. For users,
see <https://mise.jdx.dev/agents.html#claude-code-plugin>.

- A change reaches users only when `version` in `plugin.json` goes up, so raise
  it with every change to the plugin.
- Merging publishes a plugin change. A marketplace change waits for the docs
  site, which is deployed with each release.
- Keep instructions about mise out of the plugin. They belong in `skills/mise`,
  which is built into mise and matches the version the user runs.
- The directory follows the
  [plugin directory's checklist](https://claude.com/docs/plugins/pre-submission-checklist).
  A reviewer has to read any variable, command substitution or second file in
  the hook script, so keep it to what is there.

`mise run test:e2e cli/test_claude_code_plugin` runs the hook and the skill's
command without Claude Code. To check the plugin itself:

```sh
claude plugin validate packaging/claude-code/mise --profile directory --strict
claude --plugin-dir packaging/claude-code/mise
```
