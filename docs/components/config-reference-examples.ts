// Hand-written mise.toml examples for the reference, keyed by a key's path as the reference
// writes it (`tasks.<name>.depends`, `tools.<github:…>`). The key explorer shows one of these
// for the selected key and writes a snippet from the key's type only where there is none.
//
// An example is a whole, realistic mise.toml excerpt, not a fragment of syntax: it shows the
// key the way a project would use it, with the neighbours that make it make sense. Every one
// is parsed and checked against schema/mise.json by config-reference-examples.test.ts, so an
// option that is renamed or removed fails the build instead of staying in the docs.

// `toml` drops the newline that starts each example.
const toml = (strings: TemplateStringsArray) => strings[0].replace(/^\n/, "");

export const examples: Record<string, string> = {
  // ---------------------------------------------------------------- packages
  packages: toml`
[settings]
experimental = true
lockfile = true

# Use a mise version that supports lockfile revision 7 on every machine.
# Older writers can replace the lockfile and discard pins.
# On Unix, run mise lock, then mise install --locked. For lockfiles older
# than revision 5, use mise lock --upgrade first. With pkg-config installed,
# check the version with mise exec -- pkg-config --modversion zlib.
# Resolution uses Conda metadata. Installation rejects archives requiring
# binary prefix relocation, package hooks or a Python environment.
[packages]
zlib = "*"
`,
  "packages.<key>": toml`
[packages]
"conda:zlib" = ">=1.2"
`,
  "tasks.<name>.packages": toml`
[tasks.build]
run = "make"

[tasks.build.packages]
zlib = "*"
`,
  // ---------------------------------------------------------------- tools
  tools: toml`
[tools]
node = "22"                       # the latest 22.x
python = ["3.13", "3.12"]         # both installed; the first is the default
terraform = "latest"
"npm:prettier" = "3"              # tools from any backend, not just the registry
"github:cli/cli" = "2"
`,
  "tools.<tool>": toml`
[tools]
go = "1.24"
python = ["3.13", "3.12"]         # the first version is the default

[tools.node]
version = "22"
postinstall = "corepack enable"

[tools.terraform]
version = "1.9"
os = ["linux", "macos"]
`,
  "tools.<tool>.version": toml`
[tools.node]
version = "22"                    # a prefix: the newest 22.x.y

[tools.python]
version = "latest"

[tools.ruby]
version = "ref:master"            # build a branch or tag from source
`,
  "tools.<tool>.os": toml`
# Only install on the systems that need it.
[tools.watchman]
version = "latest"
os = ["linux", "macos"]

[tools."aqua:microsoft/PowerShell"]
version = "latest"
os = "windows"
`,
  "tools.<tool>.postinstall": toml`
[tools.node]
version = "22"
postinstall = "corepack enable"

[tools.python]
version = "3.13"
postinstall = { run = "python -m pip install --upgrade pip", when = "always" }
`,
  "tools.<tool>.preuninstall": toml`
[tools.node]
version = "22"
preuninstall = 'echo "removing node $MISE_TOOL_VERSION"'
`,
  "tools.<tool>.postuninstall": toml`
[tools.node]
version = "22"
postinstall = 'node --version > ~/.node-"$MISE_TOOL_VERSION"'
postuninstall = 'rm -f ~/.node-"$MISE_TOOL_VERSION"'
`,
  "tools.<tool>.install_env": toml`
[tools.ruby]
version = "3.4"
install_env = { RUBY_CONFIGURE_OPTS = "--disable-install-doc" }

[tools.python]
version = "3.13"
install_env = { PYTHON_CONFIGURE_OPTS = "--enable-shared" }
`,
  "tools.<tool>.depends": toml`
# Install node first, then the CLI that is installed with npm.
[tools]
node = "22"

[tools."npm:typescript"]
version = "5"
depends = ["node"]
`,
  "tools.<tool>.lazy": toml`
# Installed the first time its shim runs, not by \`mise install\`
[tools.terraform]
version = "1.9"
lazy = true
`,
  "tools.<tool>.minimum_release_age": toml`
# Skip versions that were released less than a week ago.
[tools.node]
version = "latest"
minimum_release_age = "7d"
`,
  "tools.<tool>.auto_update": toml`
# In global config: update the tool before it runs, checking at most every 12 hours
[tools.node]
version = "22"
auto_update = "12h"
`,
  "tools.<tool>.platforms": toml`
[tools."http:my-cli"]
version = "1.2.3"

[tools."http:my-cli".platforms]
linux-x64 = { url = "https://example.com/my-cli-1.2.3-linux-amd64.tar.gz" }
macos-arm64 = { url = "https://example.com/my-cli-1.2.3-darwin-arm64.tar.gz" }
`,
  "tools.<github:…>": toml`
[tools]
"github:cli/cli" = "2"            # a release of any GitHub repository

[tools."github:BurntSushi/ripgrep"]
version = "14"
asset_pattern = "ripgrep-*-x86_64-unknown-linux-musl.tar.gz"
bin = "rg"
`,
  "tools.<github:…>.asset_pattern": toml`
[tools."github:BurntSushi/ripgrep"]
version = "14"
asset_pattern = "ripgrep-*-x86_64-unknown-linux-musl.tar.gz"
`,
  "tools.<github:…>.platforms": toml`
[tools."github:BurntSushi/ripgrep"]
version = "14"

[tools."github:BurntSushi/ripgrep".platforms]
linux-x64 = { asset_pattern = "ripgrep-*-x86_64-unknown-linux-musl.tar.gz" }
macos-arm64 = { asset_pattern = "ripgrep-*-aarch64-apple-darwin.tar.gz" }
`,
  "tools.<github:…>.bin": toml`
# The executable has a different name than the repository.
[tools."github:BurntSushi/ripgrep"]
version = "14"
bin = "rg"
`,
  "tools.<github:…>.version_prefix": toml`
# Tags look like "v1.2.3" or "release-1.2.3".
[tools."github:owner/tool"]
version = "1.2.3"
version_prefix = "release-"
`,
  "tools.<github:…>.checksum": toml`
[tools."github:owner/tool"]
version = "1.2.3"
checksum = "sha256:3b7a5e1f0c7d4a8e9f2b6c1d0e5a4f8b7c3d2e1a0f9b8c7d6e5f4a3b2c1d0e9f"
`,
  "tools.<github:…>.strip_components": toml`
# Skip the top-level directory inside the archive.
[tools."github:owner/tool"]
version = "1.2.3"
strip_components = 1
`,
  "tools.<github:…>.rename_exe": toml`
[tools."github:owner/tool"]
version = "1.2.3"
rename_exe = "tool-linux-amd64"
`,
  "tools.<gitlab:…>": toml`
[tools."gitlab:gitlab-org/cli"]
version = "1"
asset_pattern = "glab_*_linux_amd64.tar.gz"
`,
  "tools.<http:…>": toml`
[tools."http:my-cli"]
version = "1.2.3"
url = "https://example.com/my-cli-{{ version }}-linux-amd64.tar.gz"
checksum = "sha256:3b7a5e1f0c7d4a8e9f2b6c1d0e5a4f8b7c3d2e1a0f9b8c7d6e5f4a3b2c1d0e9f"
bin_path = "bin"
`,
  "tools.<http:…>.url": toml`
[tools."http:my-cli"]
version = "1.2.3"
url = "https://example.com/my-cli-{{ version }}-linux-amd64.tar.gz"
`,
  "tools.<http:…>.headers": toml`
[tools."http:internal-cli"]
version = "1.2.3"
url = "https://artifacts.example.com/internal-cli-{{ version }}.tar.gz"
headers = { Authorization = "Bearer {{ env.ARTIFACTS_TOKEN }}" }
`,
  "tools.<aqua:…>": toml`
[tools]
"aqua:BurntSushi/ripgrep" = "latest"

[tools."aqua:cli/cli"]
version = "2"
symlink_bins = true
`,
  "tools.<cargo:…>": toml`
[tools]
"cargo:ripgrep" = "latest"

[tools."cargo:cargo-edit"]
version = "latest"
features = ["vendored-libgit2"]
locked = true
`,
  "tools.<cargo:…>.features": toml`
[tools."cargo:cargo-edit"]
version = "latest"
features = ["vendored-libgit2"]
`,
  "tools.<nix:…>": toml`
[tools]
"nix:ripgrep" = "latest"

[tools."nix:pulumi-bin"]
version = "latest"
build = true
`,
  "tools.<nix:…>.build": toml`
[tools."nix:pulumi-bin"]
version = "latest"
build = true
`,
  "tools.<npm:…>": toml`
[tools]
"npm:prettier" = "3"

[tools."npm:typescript"]
version = "5"
`,
  "tools.<pypi:…>": toml`
[tools]
"pipx:black" = "latest"

[tools."pipx:httpie"]
version = "latest"
extras = ["socks"]
`,
  "tools.<pypi:…>.extras": toml`
[tools."pipx:httpie"]
version = "latest"
extras = ["socks"]
`,
  "tools.<go:…>": toml`
[tools]
"go:golang.org/x/tools/gopls" = "latest"

[tools."go:github.com/golangci/golangci-lint/cmd/golangci-lint"]
version = "latest"
tags = ["osusergo"]
`,
  "tools.<gem:…>": toml`
[tools]
"gem:rubocop" = "latest"

[tools."gem:rails"]
version = "7"
`,
  "tools.<conda:…>": toml`
[tools."conda:ffmpeg"]
version = "latest"
channel = "conda-forge"
`,
  "tools.python": toml`
[tools.python]
version = "3.13"
patch_sysconfig = true
`,
  "tools.java": toml`
[tools.java]
version = "temurin-21"
release_type = "ga"
`,
  "tools.rust": toml`
[tools.rust]
version = "stable"
profile = "minimal"
components = ["clippy", "rustfmt"]
targets = ["wasm32-unknown-unknown"]
`,
  "tools.rust.components": toml`
[tools.rust]
version = "stable"
components = ["clippy", "rustfmt", "rust-analyzer"]
`,
  "tools.rust.targets": toml`
[tools.rust]
version = "stable"
targets = ["wasm32-unknown-unknown", "aarch64-unknown-linux-gnu"]
`,
  "tools.dotnet": toml`
[tools.dotnet]
version = "9"
runtime = "aspnetcore"
`,

  // ---------------------------------------------------------------- tool_alias, alias
  tool_alias: toml`
[tool_alias]
# \`tf\` is another name for terraform, and \`my-cli\` installs from a GitHub release.
tf = "terraform"
my-cli = "github:my-org/my-cli"
`,
  "tool_alias.<tool>": toml`
[tool_alias]
tf = "terraform"
"my-cli" = "github:my-org/my-cli"

[tool_alias.node.versions]
lts = "22"
stable = "24"
`,
  "tool_alias.<tool>.backend": toml`
[tool_alias.ripgrep]
backend = "aqua:BurntSushi/ripgrep"
`,
  "tool_alias.<tool>.versions": toml`
# \`mise use node@lts\` now means node 22.
[tool_alias.node.versions]
lts = "22"
stable = "24"
`,
  "tool_alias.<tool>.description": toml`
# \`mise search\` and \`mise tool\` show it.
[tool_alias.my-cli]
backend = "github:my-org/my-cli"
description = "Deploys our services"
`,
  "tool_alias.<tool>.url": toml`
[tool_alias.my-cli]
backend = "github:my-org/my-cli"
url = "https://my-org.example.com/my-cli"
`,
  "tool_alias.<tool>.os": toml`
[tool_alias.my-cli]
backend = "github:my-org/my-cli"
os = ["linux", "macos/arm64"]

# Without a backend, it replaces the registry's list for the tool.
[tool_alias.fish]
os = ["linux", "macos", "android"]
`,

  // ---------------------------------------------------------------- tasks
  tasks: toml`
[tasks.build]
description = "Compile the project"
run = "cargo build"

[tasks.test]
description = "Run the tests"
depends = ["build"]
run = "cargo test"

[tasks.lint]
run = ["cargo fmt --check", "cargo clippy"]
`,
  "tasks.<name>": toml`
# a task is a command...
[tasks.fmt]
run = "cargo fmt"

# ...or a table with options
[tasks.build]
description = "Compile the project"
depends = ["fmt"]
sources = ["src/**/*.rs", "Cargo.toml"]
outputs = ["target/debug/app"]
run = "cargo build"
`,
  "tasks.<name>.run": toml`
# One command
[tasks.build]
run = "cargo build"

# Several, run one after another
[tasks.ci]
run = [
  "cargo fmt --check",
  "cargo clippy",
  "cargo test",
]

# Other tasks, and commands, mixed
[tasks.release]
run = [
  { task = "ci" },
  "cargo publish",
]

# Start with a multi-line script
[tasks.setup]
run = """
#!/usr/bin/env bash
set -euo pipefail
npm ci
npm run build
"""
`,
  "tasks.<name>.run_windows": toml`
[tasks.clean]
run = "rm -rf dist"
run_windows = "rmdir /s /q dist"
`,
  "tasks.<name>.lock.name": toml`
[tasks.build]
run = "cargo build"
lock = [{ name = "cpu", count = 2 }]
`,
  "tasks.<name>.description": toml`
[tasks.build]
description = "Compile the project"
run = "cargo build"
`,
  "tasks.<name>.alias": toml`
[tasks.build]
alias = "b"
run = "cargo build"

[tasks.test]
alias = ["t", "check"]
run = "cargo test"
`,
  "tasks.<name>.tags": toml`
[tasks.clippy]
tags = "lint"
run = "cargo clippy"

[tasks.e2e]
tags = ["test", "slow"]
run = "./e2e/run"
`,
  "tasks.<name>.depends": toml`
[tasks.build]
run = "cargo build"

[tasks.lint]
run = "cargo clippy"

# \`mise run test\` runs build and lint (in parallel) first
[tasks.test]
depends = ["build", "lint"]
run = "cargo test"

# arguments and environment can be passed to a dependency
[tasks.release]
depends = [{ task = "build", args = ["--release"], env = { CARGO_INCREMENTAL = "0" } }]
run = "cargo publish"
`,
  "tasks.<name>.depends_post": toml`
# \`mise run build\` also runs notify afterwards
[tasks.build]
run = "cargo build"
depends_post = ["notify"]

[tasks.notify]
run = "echo build finished"
`,
  "tasks.<name>.wait_for": toml`
# lint is not required, but if it is part of the run, build waits for it
[tasks.build]
run = "cargo build"
wait_for = ["lint"]

[tasks.lint]
run = "cargo clippy"
`,
  "tasks.<name>.env": toml`
[tasks.test]
run = "cargo test"

[tasks.test.env]
RUST_BACKTRACE = "1"
DATABASE_URL = "postgres://localhost/test"
`,
  "tasks.<name>.vars": toml`
[tasks.deploy]
run = "./deploy.sh {{ vars.environment }}"

[tasks.deploy.vars]
environment = "staging"
`,
  "tasks.<name>.dir": toml`
[tasks.build-web]
dir = "web"
run = "npm run build"

[tasks.test-api]
dir = "{{ config_root }}/services/api"
run = "go test ./..."
`,
  "tasks.<name>.sources": toml`
# Skip the task when no source is newer than the outputs
[tasks.build]
sources = ["src/**/*.rs", "Cargo.toml", "Cargo.lock"]
outputs = ["target/release/app"]
run = "cargo build --release"
`,
  "tasks.<name>.outputs": toml`
[tasks.build]
sources = ["src/**/*.ts", "package.json"]
outputs = ["dist/**/*"]
run = "npm run build"
`,
  "tasks.<name>.tools": toml`
# Tools only this task needs; they are installed the first time it runs
[tasks.docs]
description = "Build the docs"
run = "mdbook build"

[tasks.docs.tools]
mdbook = "latest"
node = "22"
`,
  "tasks.<name>.tools.<tool>": toml`
[tasks.docs]
run = "mdbook build"

[tasks.docs.tools]
mdbook = "latest"
`,
  "tasks.<name>.matrix": toml`
# Runs \`npm test\` once with each Node version (experimental)
[tasks.test]
run = "npm test"
matrix = { node = ["20", "22", "24"] }
`,
  "tasks.<name>.matrix.<key>": toml`
[tasks.test]
run = "npm test"

[tasks.test.matrix]
node = ["20", "22", "24"]
`,
  "tasks.<name>.hide": toml`
# Left out of \`mise tasks\`, still runnable
[tasks.internal-setup]
hide = true
run = "./scripts/setup.sh"
`,
  "tasks.<name>.confirm": toml`
[tasks.deploy]
confirm = "Deploy to production?"
run = "./deploy.sh"

[tasks.reset-db]
confirm = { message = "This deletes all data. Continue?", default = "no" }
run = "dropdb app && createdb app"
`,
  "tasks.<name>.shell": toml`
[tasks.build]
shell = "bash -c"
run = "set -euo pipefail; make all"

[tasks.convert]
shell = "python -c"
run = "print('hello from python')"
`,
  "tasks.<name>.file": toml`
# Run a script instead of an inline command
[tasks.deploy]
file = "scripts/deploy.sh"
`,
  "tasks.<name>.usage": toml`
[tasks.greet]
usage = '''
arg "<name>" help="Who to greet"
flag "-l --loud" help="Shout"
'''
run = 'echo "Hello, \${usage_name}"'
`,
  "tasks.<name>.timeout": toml`
[tasks.integration]
timeout = "10m"
run = "cargo test --test integration"
`,
  "tasks.<name>.skip_if": toml`
# Do nothing when the output already exists
[tasks.generate]
skip_if = "test -f generated/schema.json"
run = "./scripts/generate-schema.sh"
`,
  "tasks.<name>.interactive": toml`
[tasks.login]
interactive = true
run = "aws sso login"
`,
  "tasks.<name>.output": toml`
[tasks.build]
output = "prefix"
run = "cargo build"

[tasks.watch]
output = "interleave"
run = "npm run watch"
`,
  "tasks.<name>.mise_env": toml`
[tasks.test]
# Loads mise.test.toml for this task
mise_env = "test"
run = "rspec"
`,

  "tasks.<name>.quiet": toml`
# Do not print the \`[task] $ command\` line
[tasks.version]
quiet = true
run = "cargo pkgid"
`,
  "tasks.<name>.silent": toml`
# Print nothing at all, or just hide one stream
[tasks.version]
silent = true
run = "cargo pkgid"

[tasks.probe]
silent = "stderr"
run = "./probe.sh"
`,
  "tasks.<name>.extends": toml`
[task_templates.ci]
tools = { node = "22" }
env = { CI = "1" }

[tasks.test]
extends = "ci"
run = "npm test"
`,
  "tasks.<name>.cache": toml`
[tasks.build]
run = "npm run build"
sources = ["src/**/*", "package.json"]
outputs = ["dist/**/*"]

[tasks.build.cache]
enabled = true
env = ["NODE_ENV"]
`,
  "tasks.<name>.watch": toml`
[tasks.dev]
sources = ["src/**/*"]
run = "npm run dev"

[tasks.dev.watch]
no_vcs_ignore = true
`,
  "tasks.<name>.daemons": toml`
[settings]
experimental = true

[daemons]
postgres = "18"

[tasks.dev]
daemons = "postgres"
run = "npm run dev"
`,
  "tasks.<name>.daemons.name": toml`
[settings]
experimental = true

[daemons.api]
run = "exec npm run dev"

[tasks.e2e]
daemons = { name = "api", stop = "after" }
run = "playwright test"
`,
  "tasks.<name>.daemons.stop": toml`
[settings]
experimental = true

[daemons.api]
run = "exec npm run dev"

[tasks.e2e]
daemons = { name = "api", stop = "after" }
run = "playwright test"
`,
  "tasks.<name>.secrets": toml`
[tasks.deploy]
secrets = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"]
run = "./deploy.sh"
`,
  "tasks.<name>.deny_net": toml`
[tasks.build]
run = "npm run build"
deny_net = true
allow_write = ["./dist"]
`,
  "tasks.<name>.pass_through_env": toml`
[tasks.test]
run = "cargo test"
pass_through_env = ["HOME", "CARGO_HOME"]
`,

  // ---------------------------------------------------------------- task_templates, task_config
  task_templates: toml`
[task_templates.node-ci]
tools = { node = "22" }
env = { CI = "1" }
run = "npm ci && npm run {{ vars.script }}"

[tasks.lint]
extends = "node-ci"
vars = { script = "lint" }

[tasks.test]
extends = "node-ci"
vars = { script = "test" }
`,
  "task_templates.<name>": toml`
[task_templates.node-ci]
description = "Install dependencies, then run an npm script"
tools = { node = "22" }
run = "npm ci && npm run {{ vars.script }}"

[tasks.test]
extends = "node-ci"
vars = { script = "test" }
`,
  // A template's dependencies are tasks, and a template is not a task itself, so these
  // show a task that extends the template next to the tasks it names.
  "task_templates.<name>.depends": toml`
[task_templates.cargo-test]
depends = ["build", "lint"]
run = "cargo test"

[tasks.build]
run = "cargo build"

[tasks.lint]
run = "cargo clippy"

# \`mise run test\` runs build and lint (in parallel) first
[tasks.test]
extends = "cargo-test"
`,
  "task_templates.<name>.depends_post": toml`
[task_templates.cargo-build]
run = "cargo build"
depends_post = ["notify"]

[tasks.notify]
run = "echo build finished"

# \`mise run build\` also runs notify afterwards
[tasks.build]
extends = "cargo-build"
`,
  "task_templates.<name>.wait_for": toml`
[task_templates.cargo-build]
run = "cargo build"
wait_for = ["lint"]

[tasks.lint]
run = "cargo clippy"

# lint is not required, but if it is part of the run, build waits for it
[tasks.build]
extends = "cargo-build"
`,
  task_config: toml`
[task_config]
dir = "{{ config_root }}/scripts"   # where tasks run, unless they say otherwise
shell = "bash -c"
includes = ["tasks", "scripts/tasks"]   # directories of file tasks
`,
  "task_config.includes": toml`
[task_config]
includes = ["tasks", "scripts/tasks", "mise-tasks/*"]
`,
  "task_config.excludes": toml`
[task_config]
excludes = ["tasks/experimental"]
`,
  "task_config.dir": toml`
[task_config]
dir = "{{ config_root }}"
`,
  "task_config.shell": toml`
[task_config]
shell = "bash -c"
`,
  "task_config.cascade": toml`
# Tasks in subdirectories also see this directory's tasks
[task_config]
cascade = true
`,
  "task_config.cache": toml`
[task_config.cache]
enabled = true
audit = true
env = ["CI"]
`,

  // ---------------------------------------------------------------- env
  env: toml`
[env]
NODE_ENV = "development"
DATABASE_URL = "postgres://localhost/app_dev"
PORT = 3000                                  # numbers and booleans work too
APP_ROOT = "{{ config_root }}"               # templates
PATH_EXTRA = "{{ env.HOME }}/bin"
UNWANTED = false                             # unset a variable set elsewhere

[env._]
file = ".env"                                # load a dotenv file
path = ["node_modules/.bin", "./bin"]        # prepend to PATH
`,
  "env.<NAME>": toml`
[env]
NODE_ENV = "development"
PORT = 3000
DEBUG = true
APP_ROOT = "{{ config_root }}"
GOPATH = false                    # remove it from the environment
`,
  "env.<NAME>.value": toml`
[env.API_URL]
value = "https://staging.example.com"
tools = true                      # can read what installed tools set
`,
  "env.<NAME>.default": toml`
# Keep a value that is already set; otherwise use this
[env.LOG_LEVEL]
default = "info"
`,
  "env.<NAME>.required": toml`
# Fail with this message when it is not set
[env.DATABASE_URL]
required = "Set DATABASE_URL, for example in .env.local"
`,
  "env.<NAME>.redact": toml`
# Hidden in output and logs
[env.API_TOKEN]
value = "{{ env.EXTERNAL_API_TOKEN }}"
redact = true
`,
  "env.<NAME>.tools": toml`
# Evaluated after tools are on PATH
[env.GOBIN]
value = "{{ env.GOPATH }}/bin"
tools = true
`,
  "env._": toml`
[env._]
file = ".env"
path = ["node_modules/.bin"]
source = "scripts/env.sh"
`,
  "env._.file": toml`
[env._]
file = ".env"                                    # one file

# or several, with options
# file = [".env", { path = ".env.secrets", redact = true }]
`,
  "env._.path": toml`
[env._]
path = ["node_modules/.bin", "{{ config_root }}/bin"]
`,
  "env._.source": toml`
# Run a script and keep the variables it exports
[env._]
source = "scripts/env.sh"
`,
  "env._.python.venv": toml`
[env._.python]
venv = { path = ".venv", create = true }
`,
  "env._.file.redact": toml`
[env._]
file = { path = ".env.secrets", redact = true }
`,
  "env._.file.required": toml`
# Accepted, but it changes nothing: a file that does not exist is skipped either way
[env._]
file = { path = ".env.local", required = false }
`,
  "env._.file.tools": toml`
[env._]
file = { path = ".env", tools = true }
`,
  "env._.file.expand": toml`
[env._]
file = { path = ".env", expand = true }
`,
  "env._.file.find_up": toml`
# Use the nearest .env, in this directory or above it
[env._]
file = { path = ".env", find_up = true }
`,

  // ---------------------------------------------------------------- vars
  vars: toml`
[vars]
region = "us-east-1"
image = "ghcr.io/me/app:{{ vars.region }}"

[tasks.deploy]
run = "deploy --region {{ vars.region }}"
`,
  "vars.<name>": toml`
[vars]
region = "us-east-1"
replicas = 3

[tasks.deploy]
run = "deploy --region {{ vars.region }} --replicas {{ vars.replicas }}"
`,
  "vars.<name>.prompt": toml`
# Asked once by \`mise bootstrap --prompt-vars\`, then remembered
[vars.region]
prompt = "Which region?"
default = "us-east-1"
`,
  "vars.<name>.default": toml`
[vars.region]
default = "us-east-1"
`,
  "vars.<name>.required": toml`
[vars.region]
required = "Set region in mise.local.toml"
`,
  "vars._.file": toml`
[vars._]
file = "vars.toml"
`,

  // ---------------------------------------------------------------- shell_alias, plugins, wrappers
  shell_alias: toml`
[shell_alias]
ll = "ls -la"
gs = "git status"
`,
  "shell_alias.<name>": toml`
[shell_alias]
ll = "ls -la"
`,
  plugins: toml`
[plugins]
my-tool = "https://github.com/my-org/asdf-my-tool"
`,
  wrappers: toml`
# \`cargo\` in this project runs through the wrapper, with these extras
[wrappers.cargo]
command = "cargo"
args = ["--locked"]
env = { CARGO_TERM_COLOR = "always" }
`,
  "wrappers.<command>": toml`
[wrappers.cargo]
command = "cargo"
args = ["--locked"]
env = { CARGO_TERM_COLOR = "always" }
`,
  "wrappers.<command>.daemons": toml`
# \`mycli chat\` starts ollama first; other calls do not
[wrappers.mycli]
command = "mycli"
daemons = { ollama = "{{ argv[0] == 'chat' }}" }
`,
  completions: toml`
# Upgrade all readers before sharing file or files entries.
# Remove those entries before rolling back to a run-only client.
# each key names the command to complete
[completions]
kubectl = "kubectl completion {shell}"
scw = { run = "scw autocomplete script shell={shell}", shells = ["bash", "zsh", "fish"] }
hyperfine = { file = "autocomplete/hyperfine.{shell}", shells = ["bash", "fish"] }
# turn off the completions a parent config or a packslip release provides
hk = false
`,
  "completions.<key>.file": toml`
[completions]
hyperfine = { file = "autocomplete/hyperfine.{shell}", shells = ["bash", "fish"] }
`,
  "completions.<key>.files": toml`
[completions.hyperfine.files]
fish = "autocomplete/hyperfine.fish"
zsh = "autocomplete/_hyperfine"
`,
  "completions.<key>.files.<key>": toml`
[completions.hyperfine.files]
powershell = "autocomplete/_hyperfine.ps1"
`,
  "completions.<key>": toml`
[completions]
kubectl = "kubectl completion {shell}"
`,

  // ---------------------------------------------------------------- hooks, watch_files
  hooks: toml`
[hooks]
enter = "echo 'welcome to {{ config_root }}'"
leave = "echo 'goodbye'"
postinstall = "npm install"

[[hooks.cd]]
run = "git fetch --quiet &"
`,
  "hooks.enter": toml`
[hooks]
enter = "echo 'entering the project'"

# or a list, with options
# [[hooks.enter]]
# shell = "bash"
# run = "echo 'entering the project'"
`,
  "hooks.leave": toml`
[hooks]
leave = "echo 'leaving the project'"
`,
  "hooks.cd": toml`
# Runs on every directory change inside the project
[hooks]
cd = "echo 'now in $PWD'"
`,
  "hooks.preinstall": toml`
[hooks]
preinstall = "echo 'about to install tools'"
`,
  "hooks.postinstall": toml`
[hooks]
postinstall = "npm install -g corepack"

# or run a task:
# [hooks.postinstall]
# task = "setup"
`,
  "hooks.preuninstall": toml`
[hooks]
preuninstall = "echo 'about to remove tools'"
`,
  "hooks.postuninstall": toml`
[hooks]
postuninstall = 'echo "removed: $MISE_UNINSTALLED_TOOLS"'

# or run a task:
# [hooks.postuninstall]
# task = "cleanup"
`,
  watch_files: toml`
[[watch_files]]
patterns = ["package.json", "package-lock.json"]
run = "npm install"

[[watch_files]]
patterns = ["Cargo.lock"]
task = "build"
`,

  // ---------------------------------------------------------------- config file
  settings: toml`
[settings]
experimental = true
jobs = 4
idiomatic_version_file_enable_tools = ["node", "python"]
`,
  include: toml`
include = ["mise.shared.toml", "config/ci.toml"]
`,
  min_version: toml`
# Refuse to run on a mise older than 2024.11.0
min_version = "2024.11.0"
`,
  "min_version.hard": toml`
[min_version]
hard = "2024.11.0"   # mise refuses to run with an older version
`,
  "min_version.soft": toml`
[min_version]
soft = "2025.1.0"    # mise warns, then carries on
`,
  redactions: toml`
# Their values show as [redacted] in task output and in mise's own logs.
# Raw and interactive task output is not redacted.
redactions = ["API_TOKEN", "*_SECRET"]
`,
  "secrets.fnox": toml`
[secrets.fnox]
profile = "production"
`,
  tool_config: toml`
[tool_config]
locked = true
`,
  "tool_config.locked": toml`
# Only install the versions pinned in mise.lock
[tool_config]
locked = true
`,
  _: toml`
# Free-form data for your own scripts and tools; mise ignores it
[_]
team = "platform"
owners = ["alice", "bob"]
`,

  // ---------------------------------------------------------------- upgrade pull requests
  upgrade_prs: toml`
[settings]
experimental = true

[upgrade_prs]
minimum_release_age = "7d"

[upgrade_prs.groups.tools]
tools = ["*"]

[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
breaking = "separate"
`,
  "upgrade_prs.extends": toml`
[upgrade_prs]
extends = "git::https://github.com/myorg/shared.git//upgrade-prs.toml"

# change one key of a shared group
[upgrade_prs.groups.tools]
exclude_tools = ["terraform"]
`,
  "upgrade_prs.groups": toml`
# The aube tool and its crates in one pull request, every other crate in another
[upgrade_prs.groups.aube]
tools = ["aube"]
cargo = ["aube", "aube-*"]
bump = true

[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
`,
  "upgrade_prs.groups.<key>": toml`
[upgrade_prs.groups.node-major]
tools = ["node"]
bump = true
verify = "test"
`,

  // ---------------------------------------------------------------- monorepo
  monorepo_root: toml`
monorepo_root = true

[monorepo]
config_roots = ["projects/*"]
`,
  monorepo: toml`
monorepo_root = true

[monorepo]
config_roots = ["projects/frontend", "projects/backend"]

[monorepo.path_aliases]
web = "projects/frontend"
api = "projects/backend"
`,
  "monorepo.config_roots": toml`
monorepo_root = true

[monorepo]
config_roots = ["projects/frontend", "projects/backend", "packages/*"]
`,
  "monorepo.affected_ignore": toml`
monorepo_root = true

[monorepo]
affected_ignore = ["README.md", "LICENSE", ".github/renovate.json"]
`,
  "monorepo.task_defaults": toml`
monorepo_root = true

[monorepo]
config_roots = ["stacks/*"]

# every stack's compose task runs this, and create adds the task to
# the stacks that don't declare it
[monorepo.task_defaults.compose]
create = true
run = "docker compose"
raw = true
raw_args = true
`,
  "monorepo.task_defaults.<key>": toml`
[monorepo.task_defaults.build]
sources = ["src/**/*.ts"]
outputs = ["dist/**"]
`,
  // Unlike a template, a default applies to the task of its own name, without `extends`.
  "monorepo.task_defaults.<key>.depends": toml`
monorepo_root = true

[monorepo]
config_roots = ["packages/*"]

# \`test\` in a project runs that project's build and lint (in parallel) first
[monorepo.task_defaults.test]
depends = [":build", ":lint"]
run = "cargo test"
`,
  "monorepo.task_defaults.<key>.depends_post": toml`
monorepo_root = true

[monorepo]
config_roots = ["packages/*"]

# \`build\` in a project also runs that project's notify afterwards
[monorepo.task_defaults.build]
run = "cargo build"
depends_post = [":notify"]
`,
  "monorepo.task_defaults.<key>.wait_for": toml`
monorepo_root = true

[monorepo]
config_roots = ["packages/*"]

# lint is not required, but if it is part of the run, build waits for it
[monorepo.task_defaults.build]
run = "cargo build"
wait_for = [":lint"]
`,
  "monorepo.path_aliases": toml`
monorepo_root = true

# An alias points to one of the config roots
[monorepo]
config_roots = ["projects/frontend", "projects/backend"]

[monorepo.path_aliases]
web = "projects/frontend"
api = "projects/backend"
`,

  // ---------------------------------------------------------------- project services
  deps: toml`
[settings]
experimental = true

[tools]
node = "24"

[deps.npm]
auto = true

[deps.uv]
auto = true
`,
  "deps.github-actions": toml`
# Optional installation hook, independent of the built-in upgrade command
[deps.github-actions]
run = "arbitre"
sources = [".github/workflows/*.yml"]
`,
  "deps.docker": toml`
# Optional installation hook, independent of the built-in upgrade command
[deps.docker]
run = "docker build -t local-app ."
sources = ["Dockerfile"]
`,
  "deps.kubernetes": toml`
# Optional installation hook, independent of the built-in upgrade command
[deps.kubernetes]
run = "kubectl apply -k k8s"
sources = ["k8s/**/*.yaml", "k8s/**/*.yml"]
`,
  "deps.helm": toml`
# Optional installation hook, independent of the built-in upgrade command
[deps.helm]
run = "helm dependency build chart"
sources = ["chart/Chart.lock"]
outputs = ["chart/charts/*.tgz"]
`,
  "deps.gradle": toml`
# Optional installation hook, independent of the built-in upgrade command
[deps.gradle]
run = "./gradlew dependencies"
sources = ["**/*.gradle", "**/*.gradle.kts", "gradle/libs.versions.toml"]
`,
  "deps.maven": toml`
# Optional installation hook, independent of the built-in upgrade command
[deps.maven]
run = "mvn --batch-mode dependency:go-offline"
sources = ["**/pom.xml"]
`,
  "deps.nix": toml`
# Optional installation hook, independent of the built-in upgrade command
[deps.nix]
run = "nix develop --command true"
sources = ["flake.nix", "flake.lock"]
`,
  "deps.nuget": toml`
# Optional installation hook, independent of the built-in upgrade command
[deps.nuget]
run = "dotnet restore"
sources = ["**/*.csproj", "Directory.Packages.props", "nuget.config"]
`,
  "deps.terraform": toml`
# Optional installation hook, independent of the built-in upgrade command
[deps.terraform]
run = "terraform init -backend=false"
sources = ["*.tf", ".terraform.lock.hcl"]
`,
  "deps.cargo": toml`
[deps.cargo]
run = "cargo fetch --locked"
sources = ["Cargo.toml", "Cargo.lock"]
`,
  "deps.npm": toml`
# Run \`npm install\` automatically when package-lock.json changes
[deps.npm]
auto = true
`,
  "deps.npm.auto": toml`
[deps.npm]
auto = true
`,
  "deps.<key>": toml`
# A provider of your own
[deps.protos]
sources = ["proto/**/*.proto"]
outputs = ["gen/**/*"]
run = "buf generate"
`,
  "deps.disable": toml`
[deps]
disable = ["npm"]
`,
  oci: toml`
[oci]
from = "debian:bookworm-slim"
tag = "ghcr.io/my-org/devenv:v1"
workdir = "/workspace"
cmd = ["bash"]

[oci.env]
EDITOR = "vim"

[oci.labels]
"org.opencontainers.image.source" = "https://github.com/my-org/my-app"
`,
  "oci.from": toml`
[oci]
from = "debian:bookworm-slim"
`,
  "oci.copy": toml`
[[oci.copy]]
host = "./config"
image = "/etc/my-app"
`,
  daemons: toml`
[settings]
experimental = true

[daemons]
postgres = "18"                  # a service preset

[daemons.api]
run = "exec npm run dev"         # a command of your own
port = 3000
`,
  "daemons.<name>": toml`
[daemons]
postgres = "18"

[daemons.api]
run = "exec npm run dev"
port = 3000
`,
  daemon_templates: toml`
[daemon_templates.dev-server]
run = "exec npm run dev"
ready_delay = 1

[daemons.web]
extends = "dev-server"
port = 3000
`,
  "daemons.<name>.extends": toml`
[daemon_templates.dev-server]
run = "exec npm run dev"

[daemons.web]
extends = "dev-server"
port = 3000
`,
  "daemons.<name>.run": toml`
[daemons.api]
run = "exec npm run dev"
`,
  "daemons.<name>.task": toml`
[tasks.serve]
run = "exec npm run dev"

[daemons.api]
task = "serve"
`,
  "daemons.<name>.preset": toml`
[daemons.analytics]
preset = "postgres"
version = "18"
port = 5433
`,
  "daemons.<name>.port": toml`
[daemons.api]
run = "exec npm run dev"
port = { auto = true, base = 3000 }   # a different port in each worktree
`,
  daemon_groups: toml`
[daemons]
postgres = "18"
redis = "7"

[daemon_groups]
default = ["postgres", "redis"]
`,
  "daemon_groups.<name>": toml`
[daemon_groups]
default = ["postgres", "redis"]
full = ["default", "worker"]
`,
  daemons_settings: toml`
[daemons_settings]
namespace = "my-app"
namespace_per_worktree = true
label = "my-system"
`,
  doctor: toml`
[doctor.checks.openssl]
description = "OpenSSL development files are discoverable"
run = "pkg-config --exists openssl"
hint = "Run \`mise bootstrap packages apply\` to install the build dependencies."
`,
  "doctor.checks.<key>": toml`
[doctor.checks.database]
description = "PostgreSQL accepts connections"
run = "pg_isready --quiet"
hint = "Start it with \`mise daemons start postgres\`."
timeout = "5s"
os = ["linux", "macos"]

[doctor.checks.migrations]
description = "Database migrations are applied"
depends = ["database"]
run = "bin/migrate --check"
show_output = true    # list the missing migrations in the report
`,

  // ---------------------------------------------------------------- machine setup
  dotfiles: toml`
[dotfiles]
"~/.gitconfig" = { source = "git/config", mode = "copy" }
"~/.config/nvim" = { source = "nvim" }      # a symlink, the default mode
"~/.zshrc" = { mode = "track" }             # leave it in place, keep its history
`,
  "dotfiles.<target>": toml`
[dotfiles]
"~/.gitconfig" = { source = "git/config", mode = "copy" }
"~/.config/nvim" = { source = "nvim" }
`,
  "dotfiles.<target>.source": toml`
[dotfiles]
"~/.config/nvim" = { source = "nvim" }
`,
  "dotfiles.<target>.mode": toml`
[dotfiles]
"~/.config/nvim" = { source = "nvim", mode = "symlink" }
"~/.gitconfig" = { source = "git/config", mode = "copy" }
"~/.zshrc" = { mode = "track" }
`,
  dotfile_groups: toml`
[dotfile_groups.nvim]
root = "nvim"
target = "~/.config/nvim"
mode = "symlink-each"
exclude = ["README.md"]
`,
  "dotfile_groups.<name>": toml`
[dotfile_groups.nvim]
root = "nvim"
target = "~/.config/nvim"
mode = "symlink-each"
`,

  // ---------------------------------------------------------------- more tools
  "tools.<forgejo:…>": toml`
[tools."forgejo:forgejo/runner"]
version = "latest"
api_url = "https://code.forgejo.org/api/v1"
bin = "forgejo-runner"
`,
  "tools.<s3:…>": toml`
[tools."s3:my-tool"]
version = "1.0.0"
url = "s3://my-bucket/tools/my-tool-v{{ version }}.tar.gz"
region = "us-east-1"
`,
  "tools.<pipx:…>": toml`
[tools]
"pipx:black" = "latest"

[tools."pipx:httpie"]
version = "latest"
extras = ["socks"]
`,
  "tools.<spm:…>": toml`
[tools]
"spm:nicklockwood/SwiftFormat" = "latest"

[tools."spm:patricklorran/ios-settings"]
version = "latest"
provider = "gitlab"
`,
  "tools.<packslip:…>": toml`
[tools]
"packslip:github.com/jdx/hk" = "latest"

[tools."packslip:github.com/example/tool"]
version = "latest"
variant = "fips"
`,
  "tools.<spinel:…>": toml`
[settings]
experimental = true

[tools."spinel:tobi/try"]
version = "1.10.1"
entrypoint = "try.rb"
bin = "try"
tag_prefix = "v"
`,
  "tools.dotnet-core": toml`
[tools.dotnet-core]
version = "9"
runtime = "aspnetcore"
`,
  "tools.<tool>.platforms.<key>": toml`
[tools."http:my-cli"]
version = "1.2.3"

[tools."http:my-cli".platforms.linux-x64]
url = "https://example.com/my-cli-1.2.3-linux-amd64.tar.gz"
`,
  "tools.<tool>.platform": toml`
# \`platform\` is another name for \`platforms\`
[tools."http:my-cli"]
version = "1.2.3"

[tools."http:my-cli".platform]
linux-x64 = { url = "https://example.com/my-cli-1.2.3-linux-amd64.tar.gz" }
macos-arm64 = { url = "https://example.com/my-cli-1.2.3-darwin-arm64.tar.gz" }
`,
  "tools.<tool>.platform.<key>": toml`
[tools."http:my-cli"]
version = "1.2.3"

[tools."http:my-cli".platform.macos-arm64]
url = "https://example.com/my-cli-1.2.3-darwin-arm64.tar.gz"
`,
  "tools.<github:…>.platforms.<key>": toml`
[tools."github:BurntSushi/ripgrep"]
version = "14"

[tools."github:BurntSushi/ripgrep".platforms.macos-arm64]
asset_pattern = "ripgrep-*-aarch64-apple-darwin.tar.gz"
`,

  // ---------------------------------------------------------------- env and vars, more
  "env._.python": toml`
[env._.python]
venv = { path = ".venv", create = true }
`,
  "env.<NAME>.age": toml`
# \`mise set --age-encrypt API_KEY=…\` writes this
[env]
API_KEY = { age = "YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBN..." }

# or, to set options on it
[env.DB_PASSWORD]
age = { value = "YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBN...", format = "zstd", redact = true }
`,
  "vars.<name>.age": toml`
[vars.api_key]
age = { value = "YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBN...", format = "zstd" }
`,
  "vars._.source": toml`
[vars._]
source = "scripts/vars.sh"
`,
  secrets: toml`
[secrets.fnox]
profile = "production"
`,
  "hooks.enter.script": toml`
# Evaluated in the shell, so it can change the shell itself
[[hooks.enter]]
shell = "bash"
script = "source .venv/bin/activate"
`,
  "hooks.enter.scripts": toml`
[[hooks.enter]]
shell = "bash"
scripts = ["source .venv/bin/activate", "export APP_ENV=development"]
`,

  // ---------------------------------------------------------------- bootstrap
  bootstrap: toml`
# A machine, described: ~/.config/mise/config.toml, applied by \`mise bootstrap\`
[bootstrap.mise_shell_activate]
zsh = true

[bootstrap.user]
login_shell = "zsh"

[bootstrap.packages]
"brew:git" = "latest"
"brew:ripgrep" = "latest"
"apt:build-essential" = "latest"

[bootstrap.repos."~/src/dotfiles"]
url = "https://github.com/me/dotfiles.git"

[tools]
node = "24"
`,
  "bootstrap.health": toml`
[bootstrap.health]
os_updates = true

[bootstrap.health.postgres]
run = "pg_isready -t 5"
`,
  "bootstrap.mise_shell_activate": toml`
[bootstrap.mise_shell_activate]
zsh = true                 # \`mise activate\` in ~/.zshrc, shims in ~/.zprofile
fish = "auto"              # activation at the prompt, shims in scripts
bash = { enabled = true, mode = "shims" }
`,
  "bootstrap.user": toml`
[bootstrap.user]
login_shell = "zsh"
`,
  "bootstrap.user.login_shell": toml`
[bootstrap.user]
login_shell = "zsh"
`,
  "bootstrap.packages": toml`
[bootstrap.packages]
"apt:libssl-dev" = "latest"
"brew:postgresql@16" = "16"
"brew-cask:visual-studio-code" = "latest"
"snap:code" = { channel = "latest/stable", classic = true }
`,
  "bootstrap.packages.<key>": toml`
[bootstrap.packages]
"brew:ripgrep" = "latest"

[bootstrap.packages."apt:postgresql-16"]
version = "16"
os = "linux"
`,
  "bootstrap.packages.<key>.names.<key>": toml`
[bootstrap.packages.openssl]
names = { apt = "libssl-dev" }
`,
  "bootstrap.packages.<key>.options": toml`
[bootstrap.packages]
"brew:acme/tools/widget" = { options = ["with-extras"] }
`,
  "bootstrap.packages.<key>.override": toml`
[bootstrap.packages."winget:Microsoft.VisualStudio.2022.BuildTools"]
override = "--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools"
`,
  "bootstrap.packages.<key>.names": toml`
[bootstrap.packages.openssl]
names = { apt = "libssl-dev", dnf = "openssl-devel" }
`,
  "bootstrap.repos": toml`
[bootstrap.repos."~/src/mise"]
url = "https://github.com/jdx/mise.git"
ref = "main"

[bootstrap.repos."~/src/linux"]
url = "https://github.com/torvalds/linux.git"
depth = 1
filter = "blob:none"
`,
  "bootstrap.repos.<key>": toml`
[bootstrap.repos."~/src/mise"]
url = "https://github.com/jdx/mise.git"
ref = "main"
submodules = true
`,
  "bootstrap.plugins": toml`
[bootstrap.plugins]
brew = "https://github.com/my-org/mise-package-plugin"
`,
  "bootstrap.plugins.<name>.url": toml`
[bootstrap.plugins.ps5-config]
url = "git::https://github.com/my-org/mise-plugins.git//ps5-config"
version = "0.3"
version_prefix = "ps5-config-v"
`,
  "bootstrap.plugins.<name>.version": toml`
[bootstrap.plugins.ps5-config]
url = "git::https://github.com/my-org/mise-plugins.git//ps5-config"
version = "0.3"
version_prefix = "ps5-config-v"
`,
  "bootstrap.plugins.<name>.version_prefix": toml`
[bootstrap.plugins.ps5-config]
url = "git::https://github.com/my-org/mise-plugins.git//ps5-config"
version = "0.3"
version_prefix = "ps5-config-v"
`,
  "bootstrap.files": toml`
[bootstrap.files."/etc/ssh/sshd_config.d/10-hardening.conf"]
content = """
PermitRootLogin no
PasswordAuthentication no
"""
mode = "0644"
notify = ["sshd"]
os = "linux"
`,
  "bootstrap.files.<key>": toml`
[bootstrap.files."/etc/motd"]
source = "files/motd.tera"
template = true
owner = "root"
group = "root"
mode = "0644"
`,
  "bootstrap.files.<key>.block": toml`
[bootstrap.files."/etc/hosts"]
block = "127.0.0.1 dev.local"
id = "dev"
`,
  "bootstrap.files.<key>.id": toml`
[bootstrap.files."/etc/hosts"]
block = "127.0.0.1 dev.local"
id = "dev"
`,
  "bootstrap.directories": toml`
[bootstrap.directories."/srv/app"]
owner = "deploy"
group = "deploy"
mode = "0750"
`,
  "bootstrap.directories.<key>": toml`
[bootstrap.directories."/srv/app/cache"]
owner = "deploy"
mode = "0700"
phase = "post-packages"
`,
  "bootstrap.files.<key>.on_change": toml`
[bootstrap.files."/etc/sysctl.d/99-inotify.conf"]
content = "fs.inotify.max_user_watches = 524288"
on_change = "sudo sysctl --system"
`,
  "bootstrap.directories.<key>.on_change": toml`
[bootstrap.directories."/etc/udev/rules.d"]
on_change = ["sudo udevadm control --reload-rules", "sudo udevadm trigger"]
`,
  "bootstrap.services": toml`
[bootstrap.services.sshd]
state = "running"
enabled = true

[bootstrap.services.notes-sync]
scope = "user"
command = "mise run sync-notes"
restart = "on-failure"
`,
  "bootstrap.services.<key>": toml`
[bootstrap.services.notes-sync]
scope = "user"
command = "mise run sync-notes"
description = "Sync notes"
working_directory = "~/notes"
environment = { RSYNC_RSH = "ssh" }
`,
  "bootstrap.services.<key>.os": toml`
[bootstrap.services.ssh-agent]
scope = "user"
os = ["linux"]
command = "ssh-agent -D -a %t/ssh-agent.socket"
`,
  "bootstrap.compose": toml`
[bootstrap.compose.app]
project_dir = "/srv/app"
files = ["compose.yaml"]
depends_on = ["package:apt:docker.io", "service:docker"]
`,
  "bootstrap.compose.<key>": toml`
[bootstrap.compose.app]
project_dir = "/srv/app"
files = ["compose.yaml", "compose.prod.yaml"]
profiles = ["prod"]
oneshot = ["migrate"]
pull = "always"
`,
  "bootstrap.compose.<key>.secrets": toml`
[bootstrap.secrets]
database_password = "DATABASE_PASSWORD"

[bootstrap.compose.app]
project_dir = "/srv/app"
secrets = ["database_password"]
`,
  "bootstrap.compose.<key>.fnox_secrets": toml`
[bootstrap.compose.app]
project_dir = "/srv/app"
fnox_secrets = ["DATABASE_PASSWORD", "SESSION_KEY"]
`,
  "bootstrap.repeat": toml`
[bootstrap.repeat.runners]
for_each = "{{ bootstrap.host.vars.runners | default(value=1) }}"

[bootstrap.repeat.runners.directories."/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
owner = "ci"
`,
  "bootstrap.repeat.<key>": toml`
[bootstrap.repeat.runners]
for_each = "{{ bootstrap.host.vars.runners | default(value=1) }}"

[bootstrap.repeat.runners.directories."/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
owner = "ci"

[bootstrap.repeat.runners.macos.launchd.daemons."ci.runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
user = "ci"
program = "/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}/run.sh"
`,
  "bootstrap.repeat.<key>.packages.<key>": toml`
[bootstrap.repeat.utilities]
for_each = ["jq", "ripgrep"]

[bootstrap.repeat.utilities.packages]
"brew:{{ repeat.item }}" = "latest"
`,
  "bootstrap.repeat.<key>.macos": toml`
[bootstrap.repeat.runners]
for_each = 2

[bootstrap.repeat.runners.macos.launchd.daemons."ci.runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
user = "ci"
program = "/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}/run.sh"
`,
  "bootstrap.repeat.<key>.macos.launchd": toml`
[bootstrap.repeat.runners]
for_each = 2

[bootstrap.repeat.runners.macos.launchd.daemons."ci.runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
user = "ci"
program = "/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}/run.sh"
`,
  "bootstrap.repeat.<key>.linux": toml`
[bootstrap.repeat.workers]
for_each = 2

[bootstrap.repeat.workers.linux.systemd.units."worker-{{ repeat.item }}"]
exec_start = "/usr/local/bin/worker --id {{ repeat.item }}"
`,
  "bootstrap.repeat.<key>.linux.systemd": toml`
[bootstrap.repeat.workers]
for_each = 2

[bootstrap.repeat.workers.linux.systemd.units."worker-{{ repeat.item }}"]
exec_start = "/usr/local/bin/worker --id {{ repeat.item }}"
`,
  "bootstrap.remote": toml`
[bootstrap.remote]
source = "."
install_mise = true
exclude = ["node_modules", "target"]

[bootstrap.remote.hosts.build]
host = "build.example.com"
user = "deploy"
tags = ["ci"]
`,
  "bootstrap.remote.hosts": toml`
[bootstrap.remote.hosts.build]
host = "build.example.com"
user = "deploy"

[bootstrap.remote.hosts.staging]
host = "10.0.4.12"
user = "deploy"
port = 2222
tags = ["staging"]
`,
  "bootstrap.remote.hosts.<key>": toml`
[bootstrap.remote.hosts.build]
host = "build.example.com"
user = "deploy"
identity_file = "~/.ssh/id_ed25519"
ssh_options = ["StrictHostKeyChecking=accept-new"]
tags = ["ci"]
`,
  "bootstrap.remote.rollout": toml`
[bootstrap.remote.rollout]
batch_size = 1
health_check = { local = "./scripts/runners-online.sh", timeout = "10m", interval = "15s" }
`,
  "bootstrap.remote.rollout.health_check": toml`
[bootstrap.remote.rollout]
health_check = { host = "launchctl print system/dev.mise.ci.actions-runner", timeout = "10m" }
`,
  "bootstrap.remote.hooks": toml`
[bootstrap.remote.hooks]
pre-run = "gh variable set MACOS_SELF_HOSTED --body false"
post-run = { run = 'if [ "$MISE_BOOTSTRAP_REMOTE_OUTCOME" = success ]; then gh variable set MACOS_SELF_HOSTED --body true; fi', description = "Send jobs back to the self-hosted runners" }
`,
  "bootstrap.remote.hooks.pre-run": toml`
[bootstrap.remote.hooks]
pre-run = "gh variable set MACOS_SELF_HOSTED --body false"
`,
  "bootstrap.remote.hooks.post-run": toml`
[bootstrap.remote.hooks]
post-run = 'if [ "$MISE_BOOTSTRAP_REMOTE_OUTCOME" = success ]; then gh variable set MACOS_SELF_HOSTED --body true; fi'
`,
  "bootstrap.remote.hooks.pre-host": toml`
[bootstrap.remote.hooks]
pre-host = 'echo "starting $MISE_BOOTSTRAP_REMOTE_HOST"'
`,
  "bootstrap.remote.hooks.post-host": toml`
[bootstrap.remote.hooks]
post-host = 'echo "$MISE_BOOTSTRAP_REMOTE_HOST: $MISE_BOOTSTRAP_REMOTE_OUTCOME"'
`,
  "bootstrap.hooks": toml`
[bootstrap.hooks]
pre-packages = "echo starting"
post-tools = ["mise run build", "mise run test"]
final = { run = "echo finished" }
`,
  "bootstrap.secrets": toml`
[bootstrap.secrets]
GITHUB_TOKEN = "GITHUB_TOKEN"

[bootstrap.secrets.NPM_TOKEN]
env = "NPM_TOKEN"
description = "Token for the private registry"
`,
  "bootstrap.secrets.<key>.fnox_profile": toml`
[bootstrap.secrets.NPM_TOKEN]
env = "NPM_TOKEN"
fnox = "NPM_TOKEN"
fnox_profile = "prod"
`,
  "bootstrap.secrets.<key>.fnox_dir": toml`
[bootstrap.secrets.SYNCTHING_API_KEY]
env = "SYNCTHING_API_KEY"
fnox = "SYNCTHING_API_KEY"
fnox_dir = "stacks/household"
`,
  "bootstrap.groups": toml`
[bootstrap.groups.deploy]
gid = 1500
`,
  "bootstrap.groups.<key>": toml`
[bootstrap.groups.deploy]
gid = 1500
system = false
`,
  "bootstrap.users": toml`
[bootstrap.users.deploy]
group = "deploy"
groups = ["docker", "sudo"]
shell = "/bin/zsh"
home = "/home/deploy"
create_home = true
`,
  "bootstrap.users.<key>": toml`
[bootstrap.users.deploy]
uid = 1500
group = "deploy"
groups = ["docker"]
comment = "Deploy user"
`,
  "bootstrap.ssh": toml`
[bootstrap.ssh.authorized_keys.jdx]
mode = "exact"
key_files = ["keys/jdx-secretive.pub", "keys/bamboo-tpm.pub"]

[bootstrap.ssh.config."*"]
os = ["macos"]
identity_agent = "secretive"
`,
  "bootstrap.ssh.authorized_keys": toml`
[bootstrap.ssh.authorized_keys.deploy]
keys = ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIdM/MDuMaebX95SANsoQ+GnX3Ogc4IDx6RAYmLvp933 ci@example"]
`,
  "bootstrap.ssh.authorized_keys.<key>": toml`
[bootstrap.ssh.authorized_keys.jdx]
mode = "exact"                   # or "ensure", the default
key_files = ["keys/bamboo-tpm.pub"]
`,
  "bootstrap.ssh.authorized_keys.<key>.keys": toml`
[bootstrap.ssh.authorized_keys.deploy]
keys = [
  'from="10.0.0.0/8" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIdM/MDuMaebX95SANsoQ+GnX3Ogc4IDx6RAYmLvp933 ci@example',
]
`,
  "bootstrap.ssh.authorized_keys.<key>.key_files": toml`
[bootstrap.ssh.authorized_keys.jdx]
key_files = ["keys/jdx-secretive.pub", "~/.ssh/extra.pub"]
`,
  "bootstrap.ssh.authorized_keys.<key>.mode": toml`
[bootstrap.ssh.authorized_keys.jdx]
mode = "exact" # remove every key not declared, after a backup
key_files = ["keys/jdx-secretive.pub"]
`,
  "bootstrap.ssh.authorized_keys.<key>.os": toml`
[bootstrap.ssh.authorized_keys.jdx]
os = ["macos"]
key_files = ["keys/bamboo-tpm.pub"]
`,
  "bootstrap.ssh.hardware_keys": toml`
[bootstrap.ssh.hardware_keys.deploy] # ~deploy/.ssh/id_hardware.pub
`,
  "bootstrap.ssh.hardware_keys.<key>": toml`
[bootstrap.ssh.hardware_keys.deploy]
name = "id_ecdsa_tpm" # ~deploy/.ssh/id_ecdsa_tpm.pub
`,
  "bootstrap.ssh.hardware_keys.<key>.name": toml`
[bootstrap.ssh.hardware_keys.deploy]
name = "id_ecdsa_tpm"
`,
  "bootstrap.ssh.hardware_keys.<key>.os": toml`
[bootstrap.ssh.hardware_keys.deploy]
os = ["linux"]
`,
  "bootstrap.ssh.config": toml`
[bootstrap.ssh.config."mac-ci-*"]
user = "jdx"
identity_agent = "~/.ssh/tpm-agent.sock"
identity_file = "~/.ssh/id_ecdsa_tpm.pub"
identities_only = true
`,
  "bootstrap.ssh.config.<key>": toml`
[bootstrap.ssh.config.bastion]
hostname = "203.0.113.10"
port = 2222
identity_agent = "1password"
`,
  "bootstrap.ssh.config.<key>.hostname": toml`
[bootstrap.ssh.config.bastion]
hostname = "203.0.113.10"
`,
  "bootstrap.ssh.config.<key>.user": toml`
[bootstrap.ssh.config."mac-ci-*"]
user = "jdx"
`,
  "bootstrap.ssh.config.<key>.identity_agent": toml`
[bootstrap.ssh.config."*"]
os = ["macos"]
identity_agent = "secretive" # or "1password", "none", or a socket path
`,
  "bootstrap.ssh.config.<key>.identity_file": toml`
[bootstrap.ssh.config."mac-ci-*"]
identity_agent = "~/.ssh/tpm-agent.sock"
identity_file = "~/.ssh/id_ecdsa_tpm.pub"
`,
  "bootstrap.ssh.config.<key>.security_key_provider": toml`
[bootstrap.ssh.config."*"]
os = ["macos"]
identity_file = "~/.ssh/id_hardware"
security_key_provider = "/usr/lib/ssh-keychain.dylib"
`,
  "bootstrap.ssh.config.<key>.os": toml`
[bootstrap.ssh.config."*"]
os = ["macos"]
identity_agent = "secretive"
`,
  "bootstrap.tools": toml`
[bootstrap.tools.mise-ci]
tools = { rust = "1.91.1" }
env = { CARGO_HOME = "/opt/mise-ci/cargo", RUSTUP_HOME = "/opt/mise-ci/rustup" }
`,
  "bootstrap.tools.<account>": toml`
[bootstrap.tools.mise-ci]
tools = { node = ["22", "24"] }
env = { MISE_DATA_DIR = "/opt/mise-ci/mise" }
`,
  "bootstrap.tools.<account>.tools": toml`
[bootstrap.tools.mise-ci]
tools = { rust = "1.91.1", "rust[profile=minimal]" = "stable" }
`,
  "bootstrap.tools.<account>.tools.<tool>": toml`
[bootstrap.tools.mise-ci.tools]
node = ["22", "24"]
`,
  "bootstrap.tools.<account>.env": toml`
[bootstrap.tools.mise-ci]
tools = { rust = "1.91.1" }
env = { CARGO_HOME = "/opt/mise-ci/cargo", RUSTUP_HOME = "/opt/mise-ci/rustup" }
`,
  "bootstrap.tools.<account>.env.<NAME>": toml`
[bootstrap.tools.mise-ci.env]
CARGO_HOME = "/opt/mise-ci/cargo"
`,
  "bootstrap.tools.<account>.mise": toml`
[bootstrap.tools.mise-ci]
tools = { "rust[components=rustfmt,clippy]" = "stable" }
mise = "/usr/local/libexec/mise"
`,
  "bootstrap.apt": toml`
[bootstrap.apt.sources.docker]
uris = "https://download.docker.com/linux/ubuntu"
suites = "noble"
components = "stable"
key = "https://download.docker.com/linux/ubuntu/gpg"
fingerprint = "9DC858229FC7DD38854AE2D88D81803C0EBFCD88"

[bootstrap.packages]
"apt:docker-ce" = "latest"
`,
  "bootstrap.apt.sources": toml`
[bootstrap.apt.sources.git]
ppa = "git-core/ppa"
`,
  "bootstrap.apt.sources.<key>": toml`
[bootstrap.apt.sources.docker]
uris = "https://download.docker.com/linux/ubuntu"
suites = "noble"
components = "stable"
key = "https://download.docker.com/linux/ubuntu/gpg"
fingerprint = "9DC858229FC7DD38854AE2D88D81803C0EBFCD88"
`,
  "bootstrap.dnf": toml`
[bootstrap.dnf.repos.ghostty]
copr = "scottames/ghostty"

[bootstrap.packages]
"dnf:ghostty" = "latest"
`,
  "bootstrap.dnf.repos": toml`
[bootstrap.dnf.repos.ghostty]
copr = "scottames/ghostty"
`,
  "bootstrap.dnf.repos.<key>": toml`
[bootstrap.dnf.repos.ghostty]
copr = "scottames/ghostty"
`,
  "bootstrap.brew": toml`
[bootstrap.brew]
adopt = true

[bootstrap.brew.taps]
my-org = "https://github.com/my-org/homebrew-tools.git"
`,
  "bootstrap.brew.taps": toml`
[bootstrap.brew.taps]
my-org = "https://github.com/my-org/homebrew-tools.git"
`,
  "bootstrap.macos": toml`
[bootstrap.macos.launchd.agents.backup]
program = "/usr/local/bin/backup"
start_interval = 3600
`,
  "bootstrap.settings": toml`
[bootstrap.settings.macos.dock]
autohide = true

[bootstrap.settings.omarchy.appearance]
blur = true
`,
  "bootstrap.settings.git": toml`
[bootstrap.settings.git]
init.defaultBranch = "main"
pull.rebase = true
safe.directory = ["/srv/app", "/srv/web"]

[bootstrap.settings.git.user]
email = "me@example.com"
`,
  "bootstrap.settings.git.<key>": toml`
[bootstrap.settings.git]
init.defaultBranch = "main"   # a string, a boolean or an integer
safe.directory = ["/srv/app"] # every value of a key Git allows more than once
`,
  "bootstrap.settings.git.<key>.<key>": toml`
[bootstrap.settings.git.user]
email = "me@example.com"

[bootstrap.settings.git.url."git@github.com:"]
insteadOf = "https://github.com/"
`,
  "bootstrap.settings.git.<key>.<key>.<key>": toml`
[bootstrap.settings.git.url."git@github.com:"]
insteadOf = "https://github.com/"
`,
  "bootstrap.settings.host": toml`
[bootstrap.settings.host]
hostname = "{{ bootstrap.host.name }}"
timezone = "Etc/UTC"
`,
  "bootstrap.settings.host.hostname": toml`
[bootstrap.settings.host]
hostname = "web-1"
`,
  "bootstrap.settings.host.timezone": toml`
[bootstrap.settings.host]
timezone = "America/Chicago"
`,
  "bootstrap.settings.macos": toml`
[bootstrap.settings.macos.dock]
autohide = true
orientation = "left"
tilesize = 48

[bootstrap.settings.macos.finder]
show_pathbar = true
preferred_view_style = "column"

[bootstrap.settings.macos.keyboard]
key_repeat = 2
initial_key_repeat = 15

[bootstrap.settings.macos.trackpad]
tap_to_click = true
`,
  "bootstrap.settings.macos.dock": toml`
[bootstrap.settings.macos.dock]
apps = ["/Applications/Safari.app", "~/Applications/Zed.app"]
autohide = true
orientation = "left"
tilesize = 48
show_recents = false
`,
  "bootstrap.settings.macos.finder": toml`
[bootstrap.settings.macos.finder]
show_all_files = true
show_pathbar = true
show_status_bar = true
preferred_view_style = "column"
`,
  "bootstrap.settings.macos.keyboard": toml`
[bootstrap.settings.macos.keyboard]
key_repeat = 2
initial_key_repeat = 15
press_and_hold = false
automatic_capitalization = false
`,
  "bootstrap.settings.macos.trackpad": toml`
[bootstrap.settings.macos.trackpad]
tap_to_click = true
three_finger_drag = true
`,
  "bootstrap.settings.macos.defaults": toml`
[bootstrap.settings.macos.defaults."com.apple.screencapture"]
location = "~/Screenshots"
type = "png"

[bootstrap.settings.macos.defaults.NSGlobalDomain]
AppleShowAllExtensions = true
NSAutomaticQuoteSubstitutionEnabled = false
`,
  "bootstrap.settings.macos.defaults.<key>": toml`
[bootstrap.settings.macos.defaults."com.apple.screencapture"]
location = "~/Screenshots"
type = "png"
disable-shadow = true
`,
  "bootstrap.settings.macos.defaults.<key>.<key>.<key>": toml`
[bootstrap.settings.macos.defaults."com.apple.finder".FXInfoPanesExpanded]
General = true
Preview = false
`,
  "bootstrap.settings.macos.defaults.<key>.<key>.<key>.<key>": toml`
[bootstrap.settings.macos.defaults."com.apple.symbolichotkeys".AppleSymbolicHotKeys."64"]
enabled = false
`,
  "bootstrap.settings.macos.defaults.<key>.<key>.<key>.<key>.<key>": toml`
[bootstrap.settings.macos.defaults."com.apple.symbolichotkeys".AppleSymbolicHotKeys."64".value]
parameters = [32, 49, 1048576]
type = "standard"
`,
  "bootstrap.settings.macos.defaults_entries": toml`
[[bootstrap.settings.macos.defaults_entries]]
domain = "com.apple.finder"
key = "FXPreferredViewStyle"
value = "clmv"

[[bootstrap.settings.macos.defaults_entries]]
domain = "com.apple.dock"
key = "persistent-apps"
host = "current"
value = []
`,
  "bootstrap.macos.launchd": toml`
[bootstrap.macos.launchd.agents.backup]
program = "/usr/local/bin/backup"
args = ["--quiet"]
start_calendar_interval = { hour = 2, minute = 30 }
`,
  "bootstrap.macos.launchd.agents": toml`
[bootstrap.macos.launchd.agents.sync]
program = "/usr/local/bin/sync-notes"
run_at_load = true
start_interval = 3600
`,
  "bootstrap.macos.launchd.agents.<key>": toml`
[bootstrap.macos.launchd.agents.backup]
program = "/usr/local/bin/backup"
args = ["--quiet"]
start_calendar_interval = { hour = 2, minute = 30 }
stdout_path = "~/Library/Logs/backup.log"
stderr_path = "~/Library/Logs/backup.err"
`,
  "bootstrap.macos.launchd.agents.<key>.start_calendar_interval": toml`
# Every Monday at 02:30
[bootstrap.macos.launchd.agents.backup]
program = "/usr/local/bin/backup"

[bootstrap.macos.launchd.agents.backup.start_calendar_interval]
weekday = 1
hour = 2
minute = 30
`,
  "bootstrap.macos.launchd.daemons": toml`
[bootstrap.macos.launchd.daemons.runner]
user = "_runner"
program = "/opt/runner/run.sh"
run_at_load = true
keep_alive = true
`,
  "bootstrap.macos.launchd.daemons.<name>": toml`
# load only once /opt/runner/.runner exists
[bootstrap.macos.launchd.daemons.runner]
user = "_runner"
group = "staff"
program = "/opt/runner/run.sh"
working_directory = "/opt/runner"
run_at_load = true
keep_alive = true
stdout_path = "/opt/runner/log/runner.log"
requires_paths = ["/opt/runner/.runner"]
`,
  "bootstrap.settings.macos.login_items": toml`
[bootstrap.settings.macos.login_items]
apps = ["/Applications/Rectangle.app", "~/Applications/Raycast.app"]
exclusive = false
`,
  "bootstrap.macos.firewall": toml`
[bootstrap.macos.firewall]
stealth_mode = true
allow_signed_downloaded = false

[bootstrap.macos.firewall.apps]
"/opt/homebrew/bin/node" = "allow"
"/Applications/Example.app" = "block"
`,
  "bootstrap.macos.firewall.apps": toml`
[bootstrap.macos.firewall.apps]
"/opt/homebrew/bin/node" = "allow"
"~/bin/dev-server" = "block"
"/Applications/Old.app" = "absent"
`,
  "bootstrap.linux": toml`
[bootstrap.linux.firewall]
default_incoming = "deny"

[[bootstrap.linux.firewall.rules]]
name = "ssh"
port = 22
protocol = "tcp"

[bootstrap.linux.systemd.units.sync-notes]
exec_start = "/usr/bin/rsync -a %h/notes /mnt/backup"
on_calendar = "daily"
`,
  "bootstrap.linux.firewall": toml`
[bootstrap.linux.firewall]
backend = "ufw"
default_incoming = "deny"
default_outgoing = "allow"

[[bootstrap.linux.firewall.rules]]
name = "ssh"
port = 22
protocol = "tcp"
action = "limit"

[[bootstrap.linux.firewall.rules]]
name = "https"
port = 443
protocol = "tcp"
`,
  "bootstrap.linux.firewall.rules": toml`
[[bootstrap.linux.firewall.rules]]
name = "postgres-from-vpn"
port = 5432
protocol = "tcp"
source = "10.8.0.0/24"
`,
  "bootstrap.linux.systemd": toml`
[bootstrap.linux.systemd.units.sync-notes]
description = "Sync notes"
exec_start = "/usr/bin/rsync -a %h/notes /mnt/backup"
on_calendar = "daily"
persistent = true
`,
  "bootstrap.linux.systemd.units": toml`
[bootstrap.linux.systemd.units.sync-notes]
exec_start = "/usr/bin/rsync -a %h/notes /mnt/backup"
type = "oneshot"
on_calendar = "daily"
`,
  "bootstrap.linux.systemd.units.<key>": toml`
[bootstrap.linux.systemd.units.sync-notes]
description = "Sync notes"
type = "oneshot"
exec_start = "/usr/bin/rsync -a %h/notes /mnt/backup"
on_calendar = "daily"
persistent = true
`,
  "bootstrap.windows": toml`
[[bootstrap.windows.firewall.rules]]
name = "ssh-lan"
port = 22
protocol = "tcp"
source = "192.168.0.0/24"
`,
  "bootstrap.windows.environment": toml`
[bootstrap.windows.environment]
variables = { JAVA_HOME = 'C:\\Java\\jdk-21' }
path = ['%JAVA_HOME%\\bin']
`,
  "bootstrap.windows.firewall": toml`
[[bootstrap.windows.firewall.rules]]
name = "ssh-lan"
port = 22
protocol = "tcp"
source = "192.168.0.0/24"

[[bootstrap.windows.firewall.rules]]
name = "no-smtp"
direction = "outgoing"
action = "deny"
port = 25
protocol = "tcp"
`,
  "bootstrap.windows.firewall.rules": toml`
[[bootstrap.windows.firewall.rules]]
name = "app"
program = "C:/tools/app.exe"
profiles = ["domain", "private"]
`,

  // ---------------------------------------------------------------- depends and run, as tables
  "tasks.<name>.depends.task": toml`
[tasks.release]
depends = [{ task = "build", args = ["--release"] }]
run = "cargo publish"
`,
  "tasks.<name>.depends.args": toml`
[tasks.release]
depends = [{ task = "build", args = ["--release"] }]
run = "cargo publish"
`,
  "tasks.<name>.depends.env": toml`
[tasks.release]
depends = [{ task = "build", env = { CARGO_INCREMENTAL = "0" } }]
run = "cargo publish"
`,
  "tasks.<name>.depends.env.<NAME>": toml`
[tasks.release]
depends = [{ task = "build", env = { CARGO_INCREMENTAL = "0" } }]
run = "cargo publish"
`,
  "tasks.<name>.depends.optional": toml`
# Run lint first if the project defines it; no error if it does not
[tasks.test]
depends = [{ task = "lint", optional = true }]
run = "cargo test"
`,
  "tasks.<name>.run.task": toml`
[tasks.release]
run = [
  { task = "build", args = ["--release"] },
  "cargo publish",
]
`,
  "tasks.<name>.run.args": toml`
[tasks.ci]
run = [{ task = "lint", args = ["--fix"] }]
`,
  "tasks.<name>.run.env": toml`
[tasks.ci]
run = [{ task = "test", env = { CI = "1" } }]
`,
  "tasks.<name>.run.env.<NAME>": toml`
[tasks.ci]
run = [{ task = "test", env = { CI = "1" } }]
`,
  "tasks.<name>.run.tasks": toml`
# Run these tasks in parallel, then the next entry
[tasks.ci]
run = [{ tasks = ["lint", "test"] }, "echo done"]
`,
  "tasks.<name>.run.parallel": toml`
# Run these scripts in parallel, then the next entry
[tasks.check]
run = [{ parallel = ["cargo fmt --check", "cargo clippy"] }, "cargo test"]
`,
};

// Sections a task, and a task template, can set for itself, which read the same as the
// top-level section of that name.
const taskSections = { tasks: "build", task_templates: "ci" } as const;

// The example for `path`: its own, else, for a key below a task's `tools`, `packages`, `env` or `vars`,
// the top-level key's example written under a task, so `tasks.<name>.tools.python` shows
// `[tasks.build.tools]` where `tools.python` shows `[tools]`.
export function exampleFor(path: string): string | undefined {
  if (path in examples) return examples[path];
  // a root task default takes the keys of a task template
  const taskDefault = path.match(/^monorepo\.task_defaults\.<key>\.(.+)$/);
  if (taskDefault) {
    return exampleFor(`task_templates.<name>.${taskDefault[1]}`)?.replace(
      /^(\[\[?)task_templates\./gm,
      "$1monorepo.task_defaults.",
    );
  }
  // a task template takes the keys of a task
  const template = path.match(/^task_templates\.<name>\.(.+)$/);
  if (template && `tasks.<name>.${template[1]}` in examples) {
    return examples[`tasks.<name>.${template[1]}`].replace(
      /^(\[\[?)tasks\./gm,
      "$1task_templates.",
    );
  }
  const task = path.match(
    /^(tasks|task_templates)\.<name>\.((?:tools|packages|env|vars)\..+)$/,
  );
  const base = task ? exampleFor(task[2]) : undefined;
  if (task && base !== undefined) {
    const prefix = `${task[1]}.${taskSections[task[1] as keyof typeof taskSections]}`;
    return base.replace(
      /^(\[\[?)(tools|packages|env|vars)\b/gm,
      `$1${prefix}.$2`,
    );
  }
  // a deps provider takes the keys of npm's; the comment on npm's names what npm runs, so
  // the others get one that is true of every provider
  const provider = path.match(/^deps\.([a-z-]+)$/);
  if (
    provider &&
    path !== "deps.npm" &&
    path !== "deps.disable" &&
    "deps.npm" in examples
  ) {
    return examples["deps.npm"]
      .replace(
        /^#.*\n/,
        "# Run this provider before `mise exec` and `mise run` when it is stale\n",
      )
      .replace(/^\[deps\.npm\]/m, `[deps.${provider[1]}]`);
  }
  // a backend's platform tables take that backend's own options
  const platforms = path.match(
    /^tools\.<([a-z0-9-]+):…>\.(platforms?)(\.<key>)?$/,
  );
  const option = platforms && platformOptions[platforms[1]];
  if (platforms && option) {
    const name = `${platforms[1]}:${option.repository}`;
    const table = (platform: string, value: string) =>
      `[tools."${name}".${platforms[2]}.${platform}]\n${option.key} = ${value}\n`;
    const linux = table("linux-x64", option.linux);
    const tool = option.tool ? `${option.tool}\n` : "";
    return `[tools."${name}"]\nversion = "1.2.3"\n${tool}\n${
      platforms[3]
        ? linux
        : `${linux}\n${table("macos-arm64", option.macos ?? option.linux)}`
    }`;
  }
  return undefined;
}

// A repository and an option a platform can set, for each backend with platform tables:
// its value on Linux, and on macOS when it differs. `tool` is a line for the tool's own
// table: an option the backend reads there and not in a platform table.
const platformOptions: Record<
  string,
  {
    repository: string;
    key: string;
    linux: string;
    macos?: string;
    tool?: string;
  }
> = {
  github: {
    repository: "owner/tool",
    key: "asset_pattern",
    linux: '"tool-*-linux-amd64.tar.gz"',
    macos: '"tool-*-darwin-arm64.tar.gz"',
  },
  gitlab: {
    repository: "group/tool",
    key: "asset_pattern",
    linux: '"tool-*-linux-amd64.tar.gz"',
    macos: '"tool-*-darwin-arm64.tar.gz"',
  },
  forgejo: {
    repository: "owner/tool",
    key: "asset_pattern",
    linux: '"tool-*-linux-amd64.tar.gz"',
    macos: '"tool-*-darwin-arm64.tar.gz"',
  },
  http: {
    repository: "my-tool",
    key: "url",
    linux: '"https://example.com/tool-1.2.3-linux-amd64.tar.gz"',
    macos: '"https://example.com/tool-1.2.3-darwin-arm64.tar.gz"',
  },
  s3: {
    repository: "my-tool",
    key: "url",
    linux: '"s3://my-bucket/tools/tool-1.2.3-linux-amd64.tar.gz"',
    macos: '"s3://my-bucket/tools/tool-1.2.3-darwin-arm64.tar.gz"',
  },
  cargo: { repository: "cargo-edit", key: "bin", linux: '"cargo-add"' },
  // build from source on Linux, and require the release's artifact bundle on macOS
  spm: {
    repository: "owner/tool",
    key: "artifactbundle",
    linux: "false",
    macos: "true",
    tool: 'filter_bins = ["tool"]',
  },
};
