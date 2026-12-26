---
description: "Predict what a task prints when a local variable overrides a shared value, then pass a value and an argument to a child process."
---

# Which value does my task see?

Predict what `mise run show` will print. Save this file in an empty
directory. Review it, run `mise trust ./mise.toml` and try the task.

```toml [mise.toml]
[vars]
mode = "headless"
args = "--mode={{ vars.mode }}"

[tasks.show]
vars = { mode = "headed" }
run = "echo {{ vars.mode }} {{ vars.args }}"
```

```text
headed --mode=headless
```

The first word comes from the task's `mode`. The second comes from a
string mise built earlier, when it loaded the top-level `[vars]`.
Changing `mode` in the task leaves that string intact.

## Build the argument when the task runs

Replace the `run` line with the following.

<!-- schema: skip -->

```toml
run = "echo {{ vars.mode }} --mode={{ vars.mode }}"
```

Run `mise run show` again. Both references now use the task's value,
so the result is `headed --mode=headed`. These two possible modes are
fixed strings. For values that can contain shell syntax, read about
[quoting task arguments](/templates.html#task-arguments).

## Pass a value to a program

A program can read environment variables without knowing how mise renders
templates. Append the following sections to the file and save `show.mjs`
beside it.

```toml
[tools]
node = "24"

[env]
MODE = "{{ vars.mode }}"

[tasks.inspect]
usage = 'arg "<suite>"'
vars = { mode = "headed" }
run = "node show.mjs"
```

```js [show.mjs]
console.log(process.env.MODE, process.env.usage_suite)
```

Install Node with `mise install`, then run `mise run inspect smoke`. Expect `headless smoke`. The project
exported `MODE` before the task's override. The argument `smoke` arrived
separately as `usage_suite`.

Now add <code v-pre>env = { MODE = "{{ vars.mode }}" }</code> inside `[tasks.inspect]`.
Run the same command. The program should print `headed smoke`.

## Where to put the value

| What you need                      | Where to put it                                                               | When the value is available                                      |
| ---------------------------------- | ----------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| A shared value for templates       | [`[vars]`](/configuration/vars.html#when-vars-are-resolved)                   | While loading config, after that entry resolves                  |
| A variable for project programs    | [`[env]`](/environments/)                                                     | In the project's process environment                             |
| A different value for one task     | [Task `vars` and `env`](/tasks/task-configuration.html#environment-and-tools) | When mise prepares the task                                      |
| A choice made by the caller        | [Task arguments](/tasks/task-arguments.html)                                  | After argument parsing, including `usage_*` in the child process |
| A value calculated inside a script | The script itself                                                             | When its shell or runtime executes that line                     |

To see how two files can supply different defaults for the same application,
[trace Hello from config to process](/concepts/).
