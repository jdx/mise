---
description: "Highlight scripts embedded in mise.toml and metadata in file tasks, then add language-server features with otter.nvim."
socialDescription: "Highlight mise task scripts in Neovim and add language-server features with otter.nvim."
---

# Neovim

Set up Neovim for mise: connect `mise lsp` for `mise.toml` diagnostics and
completion, expose mise-managed tools to Neovim's language servers and
formatters, highlight embedded task scripts with Treesitter, and add LSP
features to embedded scripts with `otter.nvim`.

Paths below are relative to `stdpath("config")`, normally `~/.config/nvim`. The
Lua plugin specifications assume you use [`lazy.nvim`](https://github.com/folke/lazy.nvim).

## Language server and tool integration {#language-server-and-tool-integration}

Start with these three pieces so Neovim understands both `mise.toml` and the
tools your project installs:

1. Enable [`mise lsp`](/lsp.html) in Neovim 0.11 or later for schema
   diagnostics, key and tool completion, hover docs, formatting, and task
   navigation in mise config files:

   ```lua
   vim.lsp.config("mise", {
     cmd = { "mise", "lsp" },
     filetypes = { "toml" },
     root_markers = { "mise.toml", ".mise.toml" },
   })
   vim.lsp.enable("mise")
   ```

   `mise lsp` ignores non-mise TOML files such as `Cargo.toml` and
   `pyproject.toml`. If you also run another TOML language server such as Tombi
   or Taplo, pass `init_options` to turn off duplicate capabilities; see
   [Language server](/lsp.html#language-server-options).

2. Put mise's shims directory on `PATH` so language servers, formatters, and
   Neovim's terminal resolve project-pinned tools. See
   [Editors and IDEs](/ide-integration.html#neovim) for the Unix `vim.env.PATH`
   snippet (`~/.local/share/mise/shims` with `:`) and
   [Windows](/ide-integration.html#windows) for `%LOCALAPPDATA%\mise\shims`
   (with `;` as the `PATH` separator, or in Lua:
   `vim.env.PATH = vim.env.LOCALAPPDATA .. "\\mise\\shims;" .. vim.env.PATH`).
   Shims pick tool versions from the process's working directory, so start
   Neovim in the project directory or configure your language server's working
   directory to the project root.

3. For an all-in-one community plugin that wires up language servers and
   formatters from `mise.toml` and runs mise tasks inside Neovim, try
   [miser.nvim](https://github.com/carldaws/miser.nvim).

## Syntax highlighting

Before adding the queries below, install the Treesitter parsers for `toml`,
`bash`, and any injected languages you use (`kdl` for `#USAGE`, for example),
and enable Treesitter highlighting in your Neovim setup. Query files alone do
not install parsers or start highlighting; see
[Neovim's Treesitter documentation](https://neovim.io/doc/user/treesitter.html).

### Run commands

Use [Treesitter](https://github.com/nvim-treesitter/nvim-treesitter) to
highlight the code in `run` commands inside mise config files:

![run cmd syntax highlighting demo](./run-cmd-syntax-hl.png)

Create `after/queries/toml/injections.scm` with these queries:

```query
; extends

; Multiline script with an `env` shebang
(pair
  (bare_key) @key (#eq? @key "run")
  [
    (string) @injection.content @injection.language ; run = "..."
    (array (string) @injection.content @injection.language) ; run = ["...", ...]
  ]

  (#is-mise?)
  (#match? @injection.language "^['\"]{3}\\_s*#!(/[^/ \t\n]+)+/env\\s+\\w+") ; multiline shebang using env
  (#gsub! @injection.language "^.*#!/.*/env%s+([^%s]+).*" "%1") ; extract lang
  (#offset! @injection.content 0 3 0 -3) ; rm quotes
)

; Multiline script with a direct shebang
(pair
  (bare_key) @key (#eq? @key "run")
  [
    (string) @injection.content @injection.language
    (array (string) @injection.content @injection.language)
  ]

  (#is-mise?)
  (#match? @injection.language "^['\"]{3}\\_s*#!(/[^/ \t\n]+)+([ \t]+-[^\n]*)?[ \t]*\n") ; multiline shebang, optional flags
  (#gsub! @injection.language "^.*#!/[^%s]+/([^%s]+).*" "%1") ; extract lang
  (#offset! @injection.content 0 3 0 -3) ; rm quotes
)

; Multiline script without a shebang
(pair
  (bare_key) @key (#eq? @key "run")
  [
    (string) @injection.content
    (array (string) @injection.content)
  ]

  (#is-mise?)
  (#match? @injection.content "^['\"]{3}") ; multiline
  (#not-match? @injection.content "^['\"]{3}\\_s*#!") ; no shebang
  (#offset! @injection.content 0 3 0 -3) ; rm quotes
  (#set! injection.language "sh") ; mise's default inline shell
)

; Single-line command
(pair
  (bare_key) @key (#eq? @key "run")
  [
    (string) @injection.content
    (array (string) @injection.content)
  ]

  (#is-mise?)
  (#not-match? @injection.content "^['\"]{3}") ; not multiline
  (#offset! @injection.content 0 1 0 -1) ; rm quotes
  (#set! injection.language "sh") ; mise's default inline shell
)
```

The `is-mise?` predicate restricts the injections to mise files instead of every
TOML buffer. Define a shared filename check in `lua/mise_files.lua` so both
Treesitter and `otter.nvim` match the same config paths:

```lua [lua/mise_files.lua]
local M = {}

function M.is_mise_file(bufnr)
  local filepath = vim.fs.normalize(vim.api.nvim_buf_get_name(tonumber(bufnr) or 0))
  local filename = vim.fn.fnamemodify(filepath, ":t")
  return filename:match("^%.?mise.*%.toml$") ~= nil
    or filepath:match("/%.?mise/config%.toml$") ~= nil
    or filepath:match("/%.?mise/config%.local%.toml$") ~= nil
    or filepath:match("/%.?mise/config%.[^/]+%.toml$") ~= nil
    or filepath:match("/%.config/mise/mise%.toml$") ~= nil
    or filepath:match("/%.config/mise/mise%.local%.toml$") ~= nil
    or filepath:match("/%.?mise/conf%.d/[^/]+%.toml$") ~= nil
end

return M
```

Register the `is-mise?` predicate in your `nvim-treesitter` plugin spec:

```lua
{
  "nvim-treesitter/nvim-treesitter",
  init = function()
    local mise_files = require("mise_files")
    require("vim.treesitter.query").add_predicate("is-mise?", function(_, _, bufnr, _)
      return mise_files.is_mise_file(bufnr)
    end, { force = true, all = false })
  end,
},
```

Adjust `lua/mise_files.lua` if your project uses a custom config filename, such
as one set with
[`override_config_filenames`](/configuration/settings.html#override_config_filenames).

The queries handle a string `run` value and each string in a `run` array, and
leave `{ task = "..." }` steps untouched. Shebang queries match direct
interpreter paths and `/usr/bin/env <name>`, including leading whitespace before
`#!`. The extracted name must match an installed Treesitter language; wrappers
such as `env -S uv run` or versioned names such as `python3` need an extra
mapping. The `sh` fallback matches mise's default inline shell in
[TOML tasks](/tasks/toml-tasks.html#shell-shebang) (Neovim highlights `sh` with
the `bash` parser).

### `#MISE` and `#USAGE` comments in file tasks {#mise-and-usage-comments-in-file-tasks}

Treesitter can also highlight `#MISE` (TOML) and `#USAGE` (KDL) metadata
comments in [file tasks](/tasks/file-tasks.html):

![USAGE spec syntax highlighting demo](./usage-spec-syntax-hl.png)

Create `after/queries/bash/injections.scm`:

```query
; extends

; #MISE comments (TOML injection)
((comment) @injection.content
  (#lua-match? @injection.content "^#MISE ")
  (#offset! @injection.content 0 6 0 1)
  (#set! injection.language "toml"))

((comment) @injection.content
  (#lua-match? @injection.content "^# MISE ")
  (#offset! @injection.content 0 7 0 1)
  (#set! injection.language "toml"))

((comment) @injection.content
  (#lua-match? @injection.content "^#%[MISE%] ")
  (#offset! @injection.content 0 8 0 1)
  (#set! injection.language "toml"))

((comment) @injection.content
  (#lua-match? @injection.content "^# %[MISE%] ")
  (#offset! @injection.content 0 9 0 1)
  (#set! injection.language "toml"))

; #USAGE comments (combined KDL injection)
((comment) @injection.content
  (#lua-match? @injection.content "^#USAGE ")
  ; Extend one byte right to include the trailing newline
  (#offset! @injection.content 0 7 0 1)
  (#set! injection.combined)
  (#set! injection.language "kdl"))

((comment) @injection.content
  (#lua-match? @injection.content "^# USAGE ")
  (#offset! @injection.content 0 8 0 1)
  (#set! injection.combined)
  (#set! injection.language "kdl"))

((comment) @injection.content
  (#lua-match? @injection.content "^#%[USAGE%] ")
  (#offset! @injection.content 0 9 0 1)
  (#set! injection.combined)
  (#set! injection.language "kdl"))

((comment) @injection.content
  (#lua-match? @injection.content "^# %[USAGE%] ")
  (#offset! @injection.content 0 10 0 1)
  (#set! injection.combined)
  (#set! injection.language "kdl"))
```

These combined injections work on Neovim 0.11 and 0.12. Copy the same queries to
other `#`-comment languages such as `after/queries/python/injections.scm` when
their grammar uses `comment` nodes (check with `:InspectTree`).

For languages with `//` comments, such as JavaScript, create
`after/queries/javascript/injections.scm`:

```query
; extends

((comment) @injection.content
  (#lua-match? @injection.content "^//MISE ")
  (#offset! @injection.content 0 7 0 1)
  (#set! injection.language "toml"))
((comment) @injection.content
  (#lua-match? @injection.content "^// MISE ")
  (#offset! @injection.content 0 8 0 1)
  (#set! injection.language "toml"))
((comment) @injection.content
  (#lua-match? @injection.content "^//%[MISE%] ")
  (#offset! @injection.content 0 9 0 1)
  (#set! injection.language "toml"))
((comment) @injection.content
  (#lua-match? @injection.content "^// %[MISE%] ")
  (#offset! @injection.content 0 10 0 1)
  (#set! injection.language "toml"))
((comment) @injection.content
  (#lua-match? @injection.content "^//USAGE ")
  (#offset! @injection.content 0 8 0 1)
  (#set! injection.combined)
  (#set! injection.language "kdl"))
((comment) @injection.content
  (#lua-match? @injection.content "^// USAGE ")
  (#offset! @injection.content 0 9 0 1)
  (#set! injection.combined)
  (#set! injection.language "kdl"))
((comment) @injection.content
  (#lua-match? @injection.content "^//%[USAGE%] ")
  (#offset! @injection.content 0 10 0 1)
  (#set! injection.combined)
  (#set! injection.language "kdl"))
((comment) @injection.content
  (#lua-match? @injection.content "^// %[USAGE%] ")
  (#offset! @injection.content 0 11 0 1)
  (#set! injection.combined)
  (#set! injection.language "kdl"))
```

Keep the `; extends` line so Neovim appends your queries to bundled ones instead
of ignoring files in `after/`.

## Add LSP features to embedded scripts {#enable-lsp-for-embedded-lang-in-run-commands}

Use [`otter.nvim`](https://github.com/jmbuhr/otter.nvim) to attach language
servers such as `bashls` or `pyright` to the scripts embedded in `mise.toml`.
Check `mise_files.is_mise_file(args.buf)` in the `FileType` callback so otter
activates only on mise config files and leaves `Cargo.toml`, `pyproject.toml`,
and other TOML buffers alone:

```lua
{
  "jmbuhr/otter.nvim",
  dependencies = {
    "nvim-treesitter/nvim-treesitter",
  },
  config = function()
    local mise_files = require("mise_files")
    vim.api.nvim_create_autocmd({ "FileType" }, {
      pattern = { "toml" },
      group = vim.api.nvim_create_augroup("MiseOtter", { clear = true }),
      callback = function(args)
        if mise_files.is_mise_file(args.buf) then
          require("otter").activate()
        end
      end,
    })
  end,
},
```

`otter.nvim` needs both the [injection queries](#run-commands) and a configured
language server for each embedded language. It creates the virtual buffers and
routes LSP requests; it does not install language servers. See
[otter.nvim's setup guide](https://github.com/jmbuhr/otter.nvim#how-do-i-use-otternvim).

## Troubleshooting

- Run `:checkhealth vim.treesitter` to verify installed parsers, and
  `:checkhealth vim.lsp` to verify that `mise` is attached to `mise.toml`.
- Use `:InspectTree` to confirm the TOML `run` value or file-task comment
  matches the query's node types. The queries above cover `run` values;
  `run_windows` needs matching patterns.
- If a predicate is unknown, load the `nvim-treesitter` `init` block before
  opening a mise file, or remove `(#is-mise?)` to apply the query to all TOML
  files.
- If highlighting works but embedded LSP features do not, verify that the
  embedded language's server attaches in a normal standalone file first.
