---
description: "Choose a template for values that vary by machine, inline content for a short literal file, or fnox for an encrypted source."
---

# Templates and file contents

Choose a template for values that vary by machine, inline content for a short literal file, or fnox for an encrypted source.

## Templates {#templates}

A `template` entry renders its source with mise's
[Tera templates](/templates.html) on every apply:

```toml
[dotfiles]
"~/.gitconfig" = { source = "dotfiles/gitconfig.tera", mode = "template" }

[vars]
email = "you@example.com"
```

<div v-pre>

```jinja
[user]
    email = {{ vars.email }}
{% if os() == "macos" %}
[credential]
    helper = osxkeychain
{% endif %}
```

</div>

Templates can use `env`, `vars`, `exec()`, and the rest of the
[template context](/templates.html#variables). They can also read a declared
[bootstrap secret input](/bootstrap/secrets.html) with
<span v-pre>`{{ secret(name="logical_name") }}`</span>. Pass `--prompt-secrets`
to a dotfiles command to prompt securely for missing values. Applying a
template writes its rendered content and gives the target the source file's
permissions, or the ones [`permissions`](/dotfiles/lifecycle.html#permissions) sets. A later apply
also repairs changed permissions.

`env` holds the environment mise started with, plus the values your config sets
in [`[env]`](/environments/), which win when both set a variable. Entries with
[`tools = true`](/environments/#lazy-eval) are not included. A
project's `[env]` also applies to your global dotfiles when you run mise there.
Dotfiles in a root that the deprecated `[bootstrap] config_roots` selects get no
`[env]` values.

`exec()` finds the installed tools of your [`[tools]`](/dev-tools/) on `PATH`,
even when the shell you run mise from has not activated them. It also gets the
variables those tools set, such as `JAVA_HOME`, but not your `[env]`. A tool that is not
installed yet is not there, and mise does not install it to render a template.

`status`, `diff`, and `apply` render templates to compare their output. This
runs any `exec()` calls in those templates with your trusted config. Secret
values are redacted from diffs and other command output. With `--dry-run`,
mise skips rendering dotfile templates and labels them `(if changed)`. Other
config expressions can still run during a dry run, so use it only with
trusted config.

The experimental [`mise oci build`](/dev-tools/mise-oci.html#bootstrap-and-dotfiles-in-oci-images)
renders templates with a restricted context; see that page for what it
rejects.

### Share template parts between files {#template-includes}

A dotfile template can include another file, which is rendered in its place with
the same variables and functions. Here two targets share one block:

```toml
[dotfiles]
"~/.claude/CLAUDE.md" = { source = "claude.tera", mode = "template" }
"~/.codex/AGENTS.md" = { source = "codex.tera", mode = "template" }

[vars]
who = "Ada"
```

`claude.tera` has its own heading, then the shared part:

<div v-pre>

```jinja
# Claude Code
{% include "shared.tera" %}
```

</div>

`shared.tera` is itself a template:

<div v-pre>

```jinja
Rules for {{ vars.who }}.
{% if os() == "macos" %}Install packages with brew.{% endif %}
```

</div>

A relative path starts from the directory of the config file that declares the
entry, as for [`read_file()`](/templates.html#exec), in an included file too.
The name must be a literal string. An included file can include others, but not
one that includes it. A missing file is an error.

An included file can do whatever the template that includes it can, such as run
commands with `exec()`. Include only files you trust.

[Components](/templates.html#parameterized-snippets-with-components) that an
included file defines can be called from the template that includes it.

`include` also works in [blocks and merge sources](/dotfiles/edits.html) with
`template = "tera"`. It does not work in the values of `mise.toml`, and
[safe mode](/security.html#safe-mode) refuses it.

### Remove the target when a template renders empty {#remove-empty}

A template normally writes its output even when that output is empty. With
`remove_empty = true`, an output that is empty or holds only whitespace
removes the target instead. One template can then decide whether a file
exists at all, for example a work-only config:

```toml
[dotfiles]
"~/.config/app/work.toml" = { source = "work.toml.tera", mode = "template", remove_empty = true }
```

<div v-pre>

```jinja
{% if env.WORK == "1" %}
[proxy]
url = "http://proxy.example.com"
{% endif %}
```

</div>

With `WORK=1`, `mise dot apply` writes the file. Without it, the template
renders empty and the next apply removes the file. Setting the variable again
recreates it. `status` and `diff` show a pending removal before any apply.

mise removes the target only when the file is empty, holds only whitespace,
or still holds exactly what mise last wrote there. If you edited it, apply
reports a [conflict](/dotfiles/managed.html#conflicts) and keeps the file; `mise dot apply --force`
removes it anyway. A directory at the target, and a target mise cannot read
(for example one written with `permissions = "0200"`), are conflicts too.
The record of what mise wrote is [kept locally](/dotfiles/reference.html#state-files),
so on a machine that has never applied the template, an existing target with
other content is a conflict.

Parent directories that mise created for the target are removed with it once
they are empty. In the example, if `~/.config/app` did not exist before the
first apply, removing `work.toml` also removes `app`. Directories that already
existed, that still hold other files, or that another entry needs are kept.
mise removes only directories physically inside your home directory, never
the home directory itself: `/opt/app` stays for a target `/opt/app/app.toml`,
and so does `~/.config/app` when `~/.config` is a symlink to a directory
outside your home.

`remove_empty` requires `mode = "template"`. When the target is also
[tracked](/dotfiles/history.html), `mise dot rollback` and `mise dot undo`
bring back a file this removed.

## Inline content {#inline-content}

Use `content` to write a whole file from a string in the config instead of
keeping a separate source file. On Unix the file gets permissions `0600`, so
only its owner can read and write it, unless [`permissions`](/dotfiles/lifecycle.html#permissions)
sets others:

```toml
[dotfiles]
"~/.config/example.conf" = { content = "enabled = true\n" }
```

`content` takes the place of `source` and `mode`. It can be combined with
`permissions`, [`create_if_missing`](/dotfiles/managed.html#create-if-missing), `enabled`, `depends`, `requires_tools`,
and selector-only `variants`; see
[Modes and keys](/dotfiles/reference.html#modes-and-keys) for the full
compatibility table.

## Files stored in fnox {#fnox}

`mode = "fnox"` deploys a file whose content [fnox](https://fnox.jdx.dev)
stores, such as a credentials file, so the content never sits in your dotfiles
repository. fnox keys the file by the same path as the target, so the entry
takes no `source`:

```toml
[dotfiles]
"~/.npmrc" = { mode = "fnox" }
```

Store the file with fnox 1.44.0 or newer first. fnox encrypts it with one of
its providers, such as age, and keeps it in its global config:

```sh
mise use -g fnox
fnox set --file ~/.npmrc
```

`mise dot apply` runs `fnox get --file` for the target and writes the result
with permissions `0600`, unless [`permissions`](/dotfiles/lifecycle.html#permissions) sets others.
`mise dot edit ~/.npmrc` runs `fnox edit --file`, which stores your change in
fnox; apply again to deploy it. mise uses the `fnox` installed from `[tools]`,
or else the one on `PATH`, and only the one on `PATH` in
[safe mode](/security.html#safe-mode). When a variant
selects another `target`, fnox looks the file up by that path, so store it
there with `fnox set --file`. `mise dot add` does not capture fnox files,
because it would copy the secret into your dotfiles repository.

Reading a file from fnox can prompt, for example for a passphrase. `--dry-run`
lists fnox entries without reading them, and `mise dot diff` says that the
content differs without printing it. `mise dot status` reads the file to
compare it, as it renders a template. `mise oci build` skips fnox entries,
because anyone who can pull an image can read its layers.

Return to [managing a file](/dotfiles/managed.html).
