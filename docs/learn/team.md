---
description: "Commit Hello and verify that a clean clone works without personal configuration."
---

# 5. Share the project

You'll need Git with a configured author identity. From the project root
after [chapter 4](/learn/tasks.html), confirm that `.gitignore` contains
`mise.local.toml`. Initialize the repository and stage only shared files.

```sh
git init -b main
git add .gitignore mise.toml hello.mjs main.mjs hello.test.mjs
git status --short
git check-ignore mise.local.toml
```

The last command should print `mise.local.toml`. If it doesn't, fix the
ignore rule first. Check the staged diff before committing.

```sh
git commit -m "feat: add greeting and checks"
git clone . ../hello-clean
cd ../hello-clean
```

Review the cloned config, then trust your copy and run it.

```sh
mise trust ./mise.toml
mise install
mise run check
mise run hello
```

Expect the same passing test and `Hello, world!`. Compare this with
`Hello, Ada!` in the original directory. [Trace both runs](/concepts/)
if you're curious why the test passes either way.

**Try it.** Return to the original with `cd ../hello` and run `mise run hello`.
Explain why the names differ even though both directories have the same commit.
Give teammates the [fresh checkout guide](/learn/join.html).

[Next · Run on a CI worker](/learn/ci.html)
