---
description: "Select Ruby from a Rails app's .ruby-version and run its Bundler and Rails commands as mise tasks."
---

# Ruby on Rails

Pin Ruby for an existing Rails app from its `.ruby-version` file, configure
environment defaults, wire Bundler installs into your tasks, and optionally
supervise PostgreSQL and Redis with daemons. The recipe assumes `Gemfile`,
`Gemfile.lock`, `bin/rails`, and `.ruby-version`, with RuboCop in the
development group.

## Use the app's `.ruby-version` {#a-ruby-on-rails-project}

```toml [mise.toml]
[settings]
idiomatic_version_file_enable_tools = ["ruby"]

[env]
RAILS_ENV = { default = "development" }
DATABASE_URL = { default = "postgres://localhost:5432/app_development" }
_.file = ".env"

[tasks.install]
description = "Install gem dependencies with Bundler"
alias = "i"
skip_if = "bundle check"
run = "bundle install"

[tasks.server]
description = "Start the Rails server"
alias = "s"
depends = ["install"]
interactive = true
run = "bin/rails server"

[tasks.test]
description = "Run the Rails test suite"
alias = "t"
depends = ["install"]
env = { RAILS_ENV = "test", DATABASE_URL = "${TEST_DATABASE_URL:-postgres://localhost:5432/app_test}" }
run = "bin/rails test"

[tasks.lint]
description = "Run RuboCop"
alias = "l"
depends = ["install"]
run = "bundle exec rubocop"
```

`idiomatic_version_file_enable_tools = ["ruby"]` tells mise to read
`.ruby-version` (ignoring a leading `ruby-`, as in `ruby-3.4.7`), so Ruby
stays declared in one file for teammates and CI. If the app has no
`.ruby-version`, declare `ruby = "4.0"` under `[tools]` instead. See
[version files](/lang/ruby.html#version-files) for the other files mise reads.

Under `[env]`, `RAILS_ENV` and `DATABASE_URL` use
[`default`](/environments/#defaults) so CI or your shell can override them when
no `.env` file sets them, and [`_.file = ".env"`](/environments/#env-file) loads
optional local overrides when `.env` exists (keep `.env` out of version
control). Values defined in `.env` take precedence over both the defaults and
the enclosing shell; omit a variable from `.env` if you want shell overrides to
win. Because Rails reads `DATABASE_URL` in the test environment too,
`tasks.test` overrides `DATABASE_URL` with `TEST_DATABASE_URL` (falling back to
`app_test`) so test runs never touch `app_development`.

`tasks.install` uses [`skip_if = "bundle check"`](/tasks/incremental-builds.html#skip-if),
so `depends = ["install"]` skips `bundle install` whenever the active Ruby
already has the locked gems installed. `tasks.server` sets
[`interactive = true`](/tasks/task-configuration.html#interactive) so the Rails
server connects directly to your terminal's stdin, stdout, and stderr; that keeps
ANSI logs, Ctrl-C shutdown, and debugger prompts such as `binding.irb` working
as expected.

Run `mise run test`, `mise run lint`, or `mise run server` from the project
root; mise installs Ruby and runs `bundle install` first when needed. Database
creation and migrations stay with the app's own `bin/setup` or
`bin/rails db:prepare`.

mise installs precompiled Ruby where a build exists for your platform. For
source builds and the system libraries they need, see
[compiling with ruby-build](/lang/ruby.html#compiling-with-ruby-build).

## Manage gems automatically with `[deps.bundler]` {#manage-gems-with-deps-bundler}

The experimental [`[deps.bundler]`](/dev-tools/deps.html) provider replaces the
manual `install` task and runs `bundle install` automatically before `mise run`
and `mise exec` whenever gems are out of date. By default it tracks `Gemfile`,
`Gemfile.lock`, optional `vendor/bundle/`, and the resolved Ruby version:

```toml [mise.toml]
[settings]
experimental = true
idiomatic_version_file_enable_tools = ["ruby"]

[deps.bundler]
auto = true
skip_if = "bundle check --dry-run"

[tasks.server]
description = "Start the Rails server"
alias = "s"
interactive = true
run = "bin/rails server"

[tasks.test]
description = "Run the Rails test suite"
alias = "t"
env = { RAILS_ENV = "test", DATABASE_URL = "${TEST_DATABASE_URL:-postgres://localhost:5432/app_test}" }
run = "bin/rails test"

[tasks.lint]
description = "Run RuboCop"
alias = "l"
run = "bundle exec rubocop"
```

Setting [`skip_if`](/dev-tools/deps.html#skip-if) replaces mise's file and
Ruby-version tracking with Bundler's own check: the exit status of
`bundle check --dry-run` alone decides freshness, which helps when gems live
outside the project directory (for example across Git worktrees). Omit `skip_if`
if you want mise to rerun `bundle install` whenever `Gemfile`, `Gemfile.lock`,
or the active Ruby version changes. Inspect provider freshness or run it
manually with:

```sh
mise deps install bundler --explain
mise deps install bundler
```

## Run PostgreSQL and Redis with daemons {#run-services-with-daemons}

For local development without a separate Docker Compose file, declare PostgreSQL
and Redis as experimental [project daemons](/daemons.html) using
[service presets](/daemons/presets.html). The presets install the servers, wait
for readiness checks, and export connection variables such as `DATABASE_URL` and
`REDIS_URL`:

```toml [mise.toml]
[settings]
experimental = true
idiomatic_version_file_enable_tools = ["ruby"]

[deps.bundler]
auto = true

[daemons]
redis = "8"

[daemons.postgres]
preset = "postgres"
version = "18"
options.database = "app_development"

[tasks.server]
description = "Start the Rails server with PostgreSQL and Redis"
alias = "s"
daemons = ["postgres", "redis"]
interactive = true
run = "bin/rails server"

[tasks.test]
description = "Run the Rails test suite with PostgreSQL and Redis"
alias = "t"
daemons = ["postgres", "redis"]
env = { RAILS_ENV = "test", DATABASE_URL = "postgres://${PGUSER:-postgres}@${PGHOST:-127.0.0.1}:${PGPORT:-5432}/app_test" }
run = "bin/rails test"
```

When you run `mise run server` or `mise run test`, `[deps.bundler]` installs
missing or stale gems, and mise starts PostgreSQL and Redis if they are not
already running and waits until both are ready. They stay running between task
invocations so repeated test runs stay fast; stop them when you are done with
`mise daemons stop`. Leave out any top-level `DATABASE_URL` in `[env]` so
`tasks.server` receives the `postgres` preset's `DATABASE_URL`
(`app_development`), while `tasks.test` overrides `DATABASE_URL` to use a
separate `app_test` database on the same PostgreSQL server (create it once with
`bin/rails db:prepare` using `RAILS_ENV=test` and that `DATABASE_URL`).
