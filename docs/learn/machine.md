---
description: "Preview machine setup separately from the Hello repository and decide what belongs in personal configuration."
---

# 9. Set up a machine

The [repository](/learn/monorepo.html) now describes the project. Your
preferred shell belongs to you. On a new machine with mise and Zsh, create
a separate directory outside Hello for a personal setup. Save this as
`mise.toml` there.

```toml [mise.toml]
[bootstrap.mise_shell_activate]
zsh = true

[tools]
node = "24"

[tasks.bootstrap]
run = "node --version"
```

Review the file and run `mise bootstrap --dry-run` from that directory.
Look for the shell startup files mise would edit if activation is missing
and the Node command it would run. A dry run leaves the shell files alone.

**Try it.** Remove the activation table and compare the two plans.
Stop here for the exercise. On a machine you intend to configure, review
[the bootstrap guide](/bootstrap/setup.html) before applying a plan with
`mise bootstrap`. It can modify files outside the project.

## Take it to your own repository

Pick one real command your team repeats and make it a task. Verify it from
a clean checkout using [the same steps as Hello](/learn/team.html). Then
choose a [language guide](/core-tools.html) or a [cookbook recipe](/mise-cookbook/)
for the next change.
