---
description: "Move from asdf, nvm, pyenv, direnv, Make or package scripts with a reversible first step."
---

# Switch to mise

Record the versions and test command that work today. Pick one project and
try it through `mise exec` before changing your shell startup files. This keeps
your normal prompt available for comparison.

| Today        | First step                                                                       | Check                                                                         |
| ------------ | -------------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| asdf         | Keep [.tool-versions](/dev-tools/comparison-to-asdf.html) and run `mise install` | Inspect `mise ls --current`                                                   |
| nvm or pyenv | Enable the version files below                                                   | Compare `mise exec -- node -v` or `mise exec -- python -V` with your baseline |
| direnv       | Move one literal export into [env](/direnv.html)                                 | Compare one non-secret variable in a child process                            |
| Make or npm  | Wrap one target in a [task](/mise-cookbook/workflows.html#make)                  | Run both entry points against the same checkout                               |

For dependency automation, [compare Renovate and Dependabot rules](/dev-tools/update-migration.html)
with mise's experimental GitHub update PRs before changing the schedule.

## Keep existing version files

If your project uses `.nvmrc` and `.python-version`, put this in `mise.toml`
and run `mise install`. Remove the entry for a runtime you don't use.

```toml
[settings]
idiomatic_version_file_enable_tools = ["node", "python"]
```

Check the source shown by `mise ls --current` before adding version requests
to `[tools]`. Defining a second source for the same version can hide updates
to the first.

## Switch the shell last

Run your existing test command through mise. When the results match, disable
the old manager's startup line for that runtime, [activate mise](/shell-setup.html)
and open a fresh terminal. Compare the direct command again. If it differs,
restore the old startup line and [check PATH order](/diagnose.html) before
removing any installations. See [adopting mise in a repository](/walkthrough.html)
for the team rollout.
