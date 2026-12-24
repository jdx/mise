# Claude Code plugins

`mise` and `mise-mcp` are installed from the marketplace in
`docs/public/claude-code/marketplace.json`, which the docs site serves at
<https://mise.jdx.dev/claude-code/marketplace.json>. Claude Code then fetches
only the plugin's directory from the `main` branch of this repository. For users,
see <https://mise.jdx.dev/agents.html#claude-code-plugin>.

- A change reaches users only when `version` in the plugin's `plugin.json` goes
  up, so raise it with every change to that plugin.
- Merging publishes a plugin change. A marketplace change waits for the docs
  site, which is deployed with each release.
- Keep instructions about mise out of the plugins. They belong in `skills/mise`,
  which is built into mise and matches the version the user runs.

`mise run test:e2e cli/test_claude_code_plugin` runs the hook, the skill's
command and the MCP server without Claude Code. To check the plugins themselves:

```sh
claude plugin validate --strict packaging/claude-code/mise
claude --plugin-dir packaging/claude-code/mise
```
