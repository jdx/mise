# mise for coding agents

[Install the plugin for your agent](https://mise.jdx.dev/agents/shells.html), then ask it
which tools and tasks the project defines. The skill points to the instructions
and documentation shipped with the mise on your `PATH`. Use a trusted
installation ahead of any checkout-controlled directory on `PATH`.

- Codex, GitHub Copilot CLI and Cursor load the skill through `plugin.json`.
  It tells the agent how to use `mise run` and `mise exec`.
- OpenCode 1 and 2 and Pi also load a shell hook. The hook runs
  `mise env --json --require-trust` in the command's directory and merges the result into
  the child environment. This can expose secrets to commands and run scripts
  from trusted configuration. If the lookup fails or times out after ten
  seconds, the command keeps its original environment. This includes older mise versions that lack the flag.
  The first command's output then has one line that says why, such as an untrusted config.
  It never repeats mise's own error, which can quote the config. Run `mise doctor` for that.
  mise reuses its last result while nothing it depends on has changed, and an older
  mise loads the config for every command.

The hook does not trust projects or install missing tools. Review the project
config before trusting it. Run `mise install` to install its tools.
If the project declares lazy tools, calling one through its shim can install
it on first use, just as it can in an activated interactive shell.

## Development

Raise `version` in `plugin.json` with every change to a file here other than this README.
CI fails a pull request that forgets. The number is the plugin's own and does not follow mise's.

From the repository root, run `mise run test:agent-plugins`. The tests check the three marketplace paths, both
OpenCode adapters and the environment lookup shared with Pi. Test the package
itself with `codex plugin marketplace add .`, `copilot plugin marketplace add .`
or `pi install ./packaging/agents/mise` in a disposable profile.
