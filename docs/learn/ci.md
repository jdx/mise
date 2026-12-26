---
description: "Run the Hello check task on GitHub Actions with the same mise.toml used on your machine."
---

# 6. Run in CI

In the original [Hello repository](/learn/team.html), save the following
as `.github/workflows/check.yml`. This example uses GitHub Actions. For
another CI system, [install mise on the worker](/continuous-integration.html)
and run the same task.

```yaml [.github/workflows/check.yml]
name: Hello
on: [push]
permissions:
  contents: read
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: jdx/mise-action@v5
      - run: mise run check
```

The action installs mise and the project's tools. The task loads its own
environment, so the workflow doesn't need shell activation or a second
copy of the Node version. Commit the workflow. On the next push to a GitHub
repository with Actions enabled, look for one passing test under **Hello**.

**Try it.** Add a step with `run: mise run hello`. Predict which name the
worker prints. Use the clean clone from chapter 5 to check your prediction
locally if you don't use GitHub. The worker gets `world` from the committed
`mise.toml`. If the value surprises you, [compare the two checkouts](/concepts/).

[Next · Lock the runtime](/learn/lock.html)
