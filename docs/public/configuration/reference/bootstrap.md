# `bootstrap` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

machine-global bootstrapping (system packages, repos, macOS defaults, launchd agents, login shell).

- `bootstrap.files` (`table`): Managed system files keyed by absolute target path.
- `bootstrap.files.<key>` (`table`): file whose content, owner, group, and mode mise manages, keyed by an absolute or ~/ target path.
- `bootstrap.files.<key>.skip` (`boolean`): leave this entry out, even if a lower config declares it: mise does nothing to what it names. Default: `false`.
- `bootstrap.files.<key>.phase` (`string`): When to apply the managed path during bootstrap; pre-packages runs before the pre-packages hook. Choices: `"pre-packages"`, `"post-packages"`. Default: `"post-packages"`.
- `bootstrap.files.<key>.source` (`string`): file to copy the content from; a relative path resolves from the declaring config's directory and ~/ from your home directory.
- `bootstrap.files.<key>.content` (`string`): inline file content; cannot be combined with source.
- `bootstrap.files.<key>.block` (`string`): block content kept between marker comments named by id, in a file mise does not own; the rest of the file is left alone, a missing file is created with just the block, and the block is appended when its markers are absent. Cannot be combined with source or content, and needs id.
- `bootstrap.files.<key>.id` (`string`): names the block's marker comments, as in "# >>> `mise:<id>` >>>"; required with block.
- `bootstrap.files.<key>.owner` (`string`): user that should own the file; left as it is when unset.
- `bootstrap.files.<key>.group` (`string`): group that should own the file; left as it is when unset.
- `bootstrap.files.<key>.mode` (`string`): octal permissions such as "0640"; defaults to "0644" for a file with source or content, or one a block creates, otherwise left as it is.
- `bootstrap.files.<key>.template` (`boolean`): render source or content with mise's template engine; without it, template syntax is written unchanged. Default: `false`.
- `bootstrap.files.<key>.remove_empty` (`boolean`): remove the target when the template renders to empty or whitespace-only content; requires template = true. Default: `false`.
- `bootstrap.files.<key>.state` (`string`): present creates or updates the file; absent removes it whatever its content. Choices: `"present"`, `"absent"`.
- `bootstrap.files.<key>.replace` (`boolean`): replace a path of another type at the target, such as an empty directory; requires source or content. Default: `false`.
- `bootstrap.files.<key>.notify` (`string[]`): system services declared in [bootstrap.services] to reload or restart when mise changes this file.
- `bootstrap.files.<key>.on_change` (`string | string[]`): command or commands to run after mise changes this file; a command that has not succeeded runs again on the next apply.
- `bootstrap.files.<key>.os` (`string | string[]`): OS or OS/arch selectors; entries on other platforms are skipped.
- `bootstrap.files.<key>.permissions` (`string`): the same as mode, under the name [dotfiles] uses; set only one of the two.
- `bootstrap.directories` (`table`): Managed system directories keyed by absolute target path.
- `bootstrap.directories.<key>` (`table`): directory whose owner, group, and mode mise manages, keyed by an absolute or ~/ target path.
- `bootstrap.directories.<key>.skip` (`boolean`): leave this entry out, even if a lower config declares it: mise does nothing to what it names. Default: `false`.
- `bootstrap.directories.<key>.phase` (`string`): When to apply the managed path during bootstrap; pre-packages runs before the pre-packages hook. Choices: `"pre-packages"`, `"post-packages"`. Default: `"post-packages"`.
- `bootstrap.directories.<key>.owner` (`string`): user that should own the directory; left as it is when unset, and parents mise creates get the system defaults.
- `bootstrap.directories.<key>.group` (`string`): group that should own the directory; left as it is when unset, and parents mise creates get the system defaults.
- `bootstrap.directories.<key>.mode` (`string`): octal permissions such as "0755"; defaults to "0755".
- `bootstrap.directories.<key>.state` (`string`): present creates the directory with any missing parents; absent removes it, which must then be empty unless recursive is set. Choices: `"present"`, `"absent"`.
- `bootstrap.directories.<key>.recursive` (`boolean`): with state = "absent", delete the directory and everything in it. Default: `false`.
- `bootstrap.directories.<key>.replace` (`boolean`): replace a path of another type at the target, such as a file. Default: `false`.
- `bootstrap.directories.<key>.notify` (`string[]`): system services declared in [bootstrap.services] to reload or restart when mise changes this directory.
- `bootstrap.directories.<key>.on_change` (`string | string[]`): command or commands to run after mise changes this directory; a command that has not succeeded runs again on the next apply.
- `bootstrap.directories.<key>.os` (`string | string[]`): OS or OS/arch selectors; entries on other platforms are skipped.
- `bootstrap.directories.<key>.permissions` (`string`): the same as mode, under the name [dotfiles] uses; set only one of the two.
- `bootstrap.dotfile_groups` (`string[]`): the dotfile groups this machine applies; when unset, every group applies. Entries without a group always apply, and a more local config's list replaces the others.
- `bootstrap.config_roots` (`string[]`, deprecated): deprecated and will be removed in mise 2027.3.3; move each selected root into a conf.d folder instead (https://mise.jdx.dev/configuration.html#conf-d-folders).
- `bootstrap.remote` (`table`): OpenSSH targets used by `mise bootstrap remote`.
- `bootstrap.remote.source` (`string`): local project directory sent to inventory hosts.
- `bootstrap.remote.mise_env` (`string[]`): default ordered config environments loaded by remote bootstrap.
- `bootstrap.remote.install_mise` (`boolean | string`): install the provisioned mise on inventory hosts instead of only staging it.
- `bootstrap.remote.copy_links` (`boolean`): dereference every symbolic link in the source archive.
- `bootstrap.remote.copy_link` (`string[]`): source-relative symbolic links to dereference.
- `bootstrap.remote.exclude` (`string[]`): additional source archive exclusion patterns.
- `bootstrap.remote.vars` (`table`): default values for `{{ bootstrap.host.vars }}` on the hosts declared in this file; a host's
own `vars` replace them key by key.
- `bootstrap.remote.hosts` (`table`): remote bootstrap inventory keyed by target name.
- `bootstrap.remote.hosts.<key>` (`table`): SSH target that `mise bootstrap remote` can bootstrap, selected by name or tag.
- `bootstrap.remote.hosts.<key>.host` (`string`): SSH host name or address.
- `bootstrap.remote.hosts.<key>.user` (`string`): SSH user.
- `bootstrap.remote.hosts.<key>.port` (`integer`): SSH port.
- `bootstrap.remote.hosts.<key>.identity_file` (`string`): SSH identity file.
- `bootstrap.remote.hosts.<key>.source` (`string`): host-specific local project directory to send.
- `bootstrap.remote.hosts.<key>.mise_env` (`string[]`): ordered config environments loaded by remote bootstrap.
- `bootstrap.remote.hosts.<key>.copy_links` (`boolean`): dereference every symbolic link in this host's source archive.
- `bootstrap.remote.hosts.<key>.copy_link` (`string[]`): source-relative symbolic links to dereference for this host.
- `bootstrap.remote.hosts.<key>.exclude` (`string[]`): additional source archive exclusion patterns for this host.
- `bootstrap.remote.hosts.<key>.ssh_options` (`string[]`): OpenSSH options passed with `-o`.
- `bootstrap.remote.hosts.<key>.tags` (`string[]`): inventory selection tags.
- `bootstrap.remote.hosts.<key>.vars` (`table`): values the host's bootstrap templates read as `{{ bootstrap.host.vars.<name> }}`; they are
sent to the host, so do not put secrets here.
- `bootstrap.remote.hosts.<key>.install_mise` (`boolean | string`): install the provisioned mise on this host instead of only staging it.
- `bootstrap.remote.hosts.<key>.mise_bin` (`string`): local mise executable to upload.
- `bootstrap.remote.hosts.<key>.remote_mise` (`string`): existing mise executable name or path on the host.
- `bootstrap.remote.hosts.<key>.bootstrap_command` (`string`): remote shell command that installs mise.
- `bootstrap.remote.hosts.<key>.health_check` (`table`): health check for this host in a rolling apply, replacing `[bootstrap.remote.rollout] health_check`. Same keys as `bootstrap.remote.rollout.health_check`.
- `bootstrap.remote.forward` (`table`): [bootstrap.secrets] inputs resolved on this machine and handed to each host's bootstrap, keyed by secret name.
- `bootstrap.remote.forward.<key>` (`boolean | table`): forward the value this machine has for the secret (its environment variable, or a --prompt-secrets prompt); false stops a less local config from forwarding it.
- `bootstrap.remote.forward.<key>.command` (`string`): shell command run on this machine before each host's bootstrap, when the secret's environment variable is unset; its standard output, without trailing line endings, is the value.
- `bootstrap.remote.hooks` (`table`): commands `mise bootstrap remote` runs on this machine, not on the hosts: before and after
the run, and before and after each host.
- `bootstrap.remote.hooks.pre-run` (`string | string[] | table`): runs once, before the first host starts; when it fails, no host starts.
- `bootstrap.remote.hooks.pre-run.run` (`string | string[]`): shell command, or commands run in order, on this machine.
- `bootstrap.remote.hooks.pre-run.description` (`string`): printed in place of the command.
- `bootstrap.remote.hooks.post-run` (`string | string[] | table`): runs once, after every host has finished, also when the run failed or was interrupted;
`MISE_BOOTSTRAP_REMOTE_OUTCOME` is `success` or `failure`.
- `bootstrap.remote.hooks.post-run.run` (`string | string[]`): shell command, or commands run in order, on this machine.
- `bootstrap.remote.hooks.post-run.description` (`string`): printed in place of the command.
- `bootstrap.remote.hooks.pre-host` (`string | string[] | table`): runs before each host's apply; when it fails, that host fails and is not applied.
- `bootstrap.remote.hooks.pre-host.run` (`string | string[]`): shell command, or commands run in order, on this machine.
- `bootstrap.remote.hooks.pre-host.description` (`string`): printed in place of the command.
- `bootstrap.remote.hooks.post-host` (`string | string[] | table`): runs after each host's apply, also when the apply failed; `MISE_BOOTSTRAP_REMOTE_OUTCOME`
is `success` or `failure`.
- `bootstrap.remote.hooks.post-host.run` (`string | string[]`): shell command, or commands run in order, on this machine.
- `bootstrap.remote.hooks.post-host.description` (`string`): printed in place of the command.
- `bootstrap.remote.rollout` (`table`): apply to the selected hosts in batches, one host at a time by default, and stop the rollout when a host fails its apply or its health check.
- `bootstrap.remote.rollout.batch_size` (`integer`): hosts applied at the same time in each batch (default: 1); the next batch starts only when every host of this one applied and passed its health check.
- `bootstrap.remote.rollout.health_check` (`table`): command that must succeed after a host's apply before the rollout moves on; a host's own `health_check` replaces it.
- `bootstrap.remote.rollout.health_check.local` (`string`): shell command run on this machine (`sh -c`, or `cmd /C` on Windows), with `MISE_REMOTE_HOST` set to the host's inventory name and `MISE_REMOTE_DESTINATION` to its `[user@]host`; exit status 0 means healthy.
- `bootstrap.remote.rollout.health_check.host` (`string`): shell command run on the host over SSH, with `MISE_REMOTE_HOST` set to its inventory name; exit status 0 means healthy.
- `bootstrap.remote.rollout.health_check.timeout` (`string`): how long to keep retrying a failing check before the host counts as failed, such as `10m` (default: `5m`, at most 7 days).
- `bootstrap.remote.rollout.health_check.interval` (`string`): how long to wait between attempts, such as `15s` (default: `10s`).
- `bootstrap.services` (`table`): System services and portable user services managed by mise bootstrap, keyed by service name.
- `bootstrap.services.<key>` (`table`): Linux systemd unit that mise starts, stops, enables, or masks (a system unit, or with scope user an existing user unit), or a user service mise defines from command or builtin.
- `bootstrap.services.<key>.skip` (`boolean`): leave this entry out, even if a lower config declares it: mise does nothing to what it names. Default: `false`.
- `bootstrap.services.<key>.state` (`string`): running or stopped; absent removes a user service's definition (user scope only); unchanged sets enabled without starting or stopping the unit (system services and existing user units only). Choices: `"running"`, `"stopped"`, `"absent"`, `"unchanged"`. Default: `"running"`.
- `bootstrap.services.<key>.enabled` (`boolean`): start the service at boot (system scope) or at login (user scope). Default: `true`.
- `bootstrap.services.<key>.masked` (`boolean`): System scope only. Default: `false`.
- `bootstrap.services.<key>.on_change` (`string`): System scope only. Choices: `"reload"`, `"restart"`, `"reload_or_restart"`, `"none"`. Default: `"reload_or_restart"`.
- `bootstrap.services.<key>.scope` (`string`): Defaults to system; builtin implies user. Choices: `"system"`, `"user"`.
- `bootstrap.services.<key>.builtin` (`string`): A mise-provided user service. Choices: `"history-watch"`, `"tool-update"`.
- `bootstrap.services.<key>.command` (`string`): User service command; mutually exclusive with builtin.
- `bootstrap.services.<key>.description` (`string`): text the service manager shows for the service; user scope only.
- `bootstrap.services.<key>.restart` (`string`): when to restart the process after it exits: on-failure, always, or never; on Windows, always and on-failure both retry failed runs only; user scope only. Choices: `"always"`, `"on-failure"`, `"never"`. Default: `"on-failure"`.
- `bootstrap.services.<key>.environment` (`table`): environment variables for the process; user scope only.
- `bootstrap.services.<key>.environment.<key>` (`string`): value of the environment variable.
- `bootstrap.services.<key>.working_directory` (`string`): directory to run the process in, with ~ expanded; user scope only.
- `bootstrap.services.<key>.requires_tools` (`boolean`): start the service only after `mise bootstrap` installs [tools] and plugin packages; user scope only. Default: `false`.
- `bootstrap.services.<key>.restart_when` (`table`): hold a restart or stop of the running service until a check passes.
- `bootstrap.services.<key>.restart_when.run` (`string`): shell command that exits 0 when the service may be restarted; run with `sh -c` (`cmd /C` on Windows) as the user who runs mise.
- `bootstrap.services.<key>.restart_when.timeout` (`string`): how long to keep running the check before giving up, such as "15m". Default: `"15m"`.
- `bootstrap.services.<key>.restart_when.interval` (`string`): how long to wait between checks, such as "10s". Default: `"10s"`.
- `bootstrap.services.<key>.restart_when.on_timeout` (`string`): what happens when the check has not passed within timeout: fail stops with an error, skip leaves the service as it is, running its old definition, and reports it as pending. Choices: `"fail"`, `"skip"`.
- `bootstrap.compose` (`table`): Docker Compose projects managed with `mise bootstrap compose`, keyed by project name. Text fields support Tera templates.
- `bootstrap.compose.<key>` (`table`): Docker Compose project that mise brings up, stops, or removes.
- `bootstrap.compose.<key>.skip` (`boolean`): leave this entry out, even if a lower config declares it: mise does nothing to what it names. Default: `false`.
- `bootstrap.compose.<key>.project_dir` (`string`): absolute directory containing the Compose project.
- `bootstrap.compose.<key>.files` (`string[]`): Compose file paths relative to project_dir unless absolute.
- `bootstrap.compose.<key>.env_files` (`string[]`): environment file paths relative to project_dir unless absolute.
- `bootstrap.compose.<key>.project_name` (`string`): optional Compose project name.
- `bootstrap.compose.<key>.profiles` (`string[]`): Compose profiles to enable, passed with --profile.
- `bootstrap.compose.<key>.services` (`string[]`): services to manage; defaults to every service the files and profiles enable.
- `bootstrap.compose.<key>.oneshot` (`string[]`): services that run once and count as converged after exiting with code 0; when services is set, they must be listed there too.
- `bootstrap.compose.<key>.state` (`string`): running (compose up), stopped (compose stop, keeping containers and data), or absent (compose down). Choices: `"running"`, `"stopped"`, `"absent"`. Default: `"running"`.
- `bootstrap.compose.<key>.pull` (`string`): image pull policy passed to compose up as --pull. Choices: `"always"`, `"missing"`, `"never"`. Default: `"missing"`.
- `bootstrap.compose.<key>.build` (`string`): auto lets Compose decide, always passes --build, never passes --no-build. Choices: `"auto"`, `"always"`, `"never"`. Default: `"auto"`.
- `bootstrap.compose.<key>.recreate` (`string`): auto lets Compose decide, always passes --force-recreate, never passes --no-recreate. Choices: `"auto"`, `"always"`, `"never"`. Default: `"auto"`.
- `bootstrap.compose.<key>.wait` (`boolean`): pass --wait to compose up, so it waits for services to be running and healthy. Default: `true`.
- `bootstrap.compose.<key>.wait_timeout` (`integer`): wait timeout in seconds.
- `bootstrap.compose.<key>.timeout` (`integer`): Compose shutdown timeout in seconds.
- `bootstrap.compose.<key>.remove_orphans` (`boolean`): remove containers for services that are no longer in the Compose model. Default: `true`.
- `bootstrap.compose.<key>.renew_anonymous_volumes` (`boolean`): pass --renew-anon-volumes to compose up, recreating anonymous volumes. Default: `false`.
- `bootstrap.compose.<key>.down_volumes` (`boolean`): pass --volumes to compose down, removing the project's volumes. Default: `false`.
- `bootstrap.compose.<key>.down_images` (`string`): images compose down removes, passed as --rmi. Choices: `"local"`, `"all"`.
- `bootstrap.compose.<key>.sudo` (`boolean`): run every Compose and engine command through sudo, for a project on the system Docker daemon. Default: `false`.
- `bootstrap.compose.<key>.command` (`string[]`): standalone Compose command.
- `bootstrap.compose.<key>.engine_command` (`string[]`): container engine command.
- `bootstrap.compose.<key>.depends_on` (`string[]`): bootstrap resource dependencies.
- `bootstrap.plugins` (`table`): package manager plugins to install with `mise bootstrap plugins apply`, keyed by manager name.
- `bootstrap.plugins.<name>` (`string | table`)
- `bootstrap.plugins.<name>.url` (`string`): plugin git URL, without a ref.
- `bootstrap.plugins.<name>.version` (`string`): `latest`, or a version or version prefix such as `0.3`, matched against the repository's git tags.
- `bootstrap.plugins.<name>.version_prefix` (`string`): what the tags put before the version, such as `ps5-config-v`.
- `bootstrap.packages` (`table`): system packages to install with `mise bootstrap packages apply`, keyed by "manager:package", or by a bare package name that mise installs with one manager chosen from system_packages.prefer (e.g. "apt:libssl-dev", "brew:postgresql@17", "dnf:openssl-devel", "pacman:base-devel").
- `bootstrap.packages.<key>` (`string | table`): version pin in the manager's native format, or "latest".
- `bootstrap.packages.<key>.skip` (`boolean`): leave this entry out, even if a lower config declares it: mise does nothing to what it names. Default: `false`.
- `bootstrap.packages.<key>.version` (`string`): version pin in the manager's native format, or "latest". Default: `"latest"`.
- `bootstrap.packages.<key>.os` (`string | string[]`): operating system or OS/architecture selectors.
- `bootstrap.packages.<key>.env` (`string | string[]`): mise environments in which this package is enabled.
- `bootstrap.packages.<key>.adopt` (`boolean`): adopt an existing identical app artifact instead of replacing it (brew-cask and macos-app).
- `bootstrap.packages.<key>.appdir` (`string`): brew-cask only: application directory for this cask and its cask dependencies; takes precedence over MISE_BREW_CASK_OPT_APPDIR.
- `bootstrap.packages.<key>.url` (`string`): macos-app only: download URL for the app archive; {{version}} is replaced with the declared version.
- `bootstrap.packages.<key>.sha256` (`string`): macos-app only: expected sha256 of the download as 64 hex characters; required with url. Homebrew's no_check sentinel is not accepted.
- `bootstrap.packages.<key>.artifact` (`string`): macos-app only: app bundle to install from the archive, e.g. Nuvio.app; required with url.
- `bootstrap.packages.<key>.cask` (`string`): macos-app only: official Homebrew cask whose current version, download, checksum and app to install, e.g. figma; the cask must install only app bundles. Cannot be combined with url, sha256, artifact, or a version pin.
- `bootstrap.packages.<key>.channel` (`string`): snap only: channel to install from and track, e.g. latest/stable or 22/edge.
- `bootstrap.packages.<key>.classic` (`boolean`): snap only: install with classic confinement.
- `bootstrap.packages.<key>.options` (`string[]`): brew only: formula build options, as `brew install --with-*` takes them without the leading dashes, e.g. ["with-custom-kernel"]; an entry with options is built from source.
- `bootstrap.packages.<key>.state` (`string`): desired package state; apt, macports, pacman, scoop, snap, zypper, and dnf layering packages with rpm-ostree support absent. Choices: `"present"`, `"absent"`. Default: `"present"`.
- `bootstrap.packages.<key>.names` (`table`): package names per manager for a key without a manager prefix, e.g. { apt = "libssl-dev", dnf = "openssl-devel" }; a manager not listed uses the key as the name.
- `bootstrap.packages.<key>.names.<key>` (`string`)
- `bootstrap.repeat` (`table`): entries declared once and applied once per item, such as one LaunchDaemon, directory and user per CI runner, keyed by a name for the block; the count can come from the host's inventory vars.
- `bootstrap.repeat.<key>` (`table`): entries declared once and applied once for each item of for_each; their keys and strings are templates that can use {{ repeat.item }} and {{ repeat.index }}.
- `bootstrap.repeat.<key>.for_each` (`integer | array | string`): the items to repeat for: a number N (the items 1 to N), an array, or a template that renders to a number or a JSON array, such as "{{ bootstrap.host.vars.runners | default(value=1) }}".
- `bootstrap.repeat.<key>.files` (`table`): [bootstrap.files] entries keyed by target path, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.files.<key>` (`table`)
- `bootstrap.repeat.<key>.directories` (`table`): [bootstrap.directories] entries keyed by target path, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.directories.<key>` (`table`)
- `bootstrap.repeat.<key>.services` (`table`): [bootstrap.services] entries keyed by service name, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.services.<key>` (`table`)
- `bootstrap.repeat.<key>.compose` (`table`): [bootstrap.compose] entries keyed by project name, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.compose.<key>` (`table`)
- `bootstrap.repeat.<key>.repos` (`table`): [bootstrap.repos] entries keyed by target path, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.repos.<key>` (`table`)
- `bootstrap.repeat.<key>.groups` (`table`): [bootstrap.groups] entries keyed by group name, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.groups.<key>` (`table`)
- `bootstrap.repeat.<key>.users` (`table`): [bootstrap.users] entries keyed by user name, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.users.<key>` (`table`)
- `bootstrap.repeat.<key>.tools` (`table`): [bootstrap.tools] entries keyed by account name, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.tools.<tool>` (`table`)
- `bootstrap.repeat.<key>.macos` (`table`): macOS launchd agents and daemons, one set per item.
- `bootstrap.repeat.<key>.macos.launchd` (`table`): macOS launchd agents and daemons, one set per item.
- `bootstrap.repeat.<key>.macos.launchd.agents` (`table`): [bootstrap.macos.launchd.agents] entries keyed by name, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.macos.launchd.agents.<key>` (`table`)
- `bootstrap.repeat.<key>.macos.launchd.daemons` (`table`): [bootstrap.macos.launchd.daemons] entries keyed by name, one set per item; the label is `dev.mise.<name>`, and keys and strings are templates.
- `bootstrap.repeat.<key>.macos.launchd.daemons.<name>` (`table`)
- `bootstrap.repeat.<key>.linux` (`table`): Linux systemd user units, one set per item.
- `bootstrap.repeat.<key>.linux.systemd` (`table`): systemd user units, one set per item.
- `bootstrap.repeat.<key>.linux.systemd.units` (`table`): [bootstrap.linux.systemd.units] entries keyed by name, one set per item; keys and strings are templates.
- `bootstrap.repeat.<key>.linux.systemd.units.<key>` (`table`)
- `bootstrap.repos` (`table`): git repositories to clone or update with `mise bootstrap repos apply`, keyed by target path.
- `bootstrap.repos.<key>` (`table`): git repository to clone to this path, then keep on ref when one is set.
- `bootstrap.repos.<key>.skip` (`boolean`): leave this entry out, even if a lower config declares it: mise does nothing to what it names. Default: `false`.
- `bootstrap.repos.<key>.url` (`string`): git repository URL.
- `bootstrap.repos.<key>.ref` (`string`): optional branch, tag, or full commit SHA to check out.
- `bootstrap.repos.<key>.filter` (`string`): partial clone filter passed to `git clone --filter`, such as `blob:none`; applies to the first clone only.
- `bootstrap.repos.<key>.depth` (`integer`): shallow clone depth passed to `git clone --depth`; applies to the first clone only.
- `bootstrap.repos.<key>.submodules` (`boolean`): clone with `--recurse-submodules`; applies to the first clone only.
- `bootstrap.repos.<key>.bare` (`boolean`): clone with `--bare`, so the path is the repository itself with no working tree; `update` runs `git fetch` in it. Cannot be combined with `ref` or `submodules`.
- `bootstrap.repos.<key>.config` (`string | string[]`): git config for the new repository as `key=value`, or a list of them, passed to `git clone --config`; applies to the first clone only.
- `bootstrap.repos.<key>.optional` (`boolean`): when git cannot clone or update this repository, warn and go on with the run instead of stopping it.
- `bootstrap.macos` (`table`): macOS-specific bootstrap config.
- `bootstrap.macos.command_line_tools` (`boolean`): install the Xcode Command Line Tools (git, clang) with softwareupdate when they are missing, before system packages; works without a GUI, unlike `xcode-select --install`.
- `bootstrap.macos.dock` (`table`, deprecated): curated Dock preferences that compile into macOS defaults. Same keys as `bootstrap.settings.macos.dock`.
- `bootstrap.macos.finder` (`table`, deprecated): curated Finder preferences that compile into macOS defaults. Same keys as `bootstrap.settings.macos.finder`.
- `bootstrap.macos.keyboard` (`table`, deprecated): curated keyboard preferences that compile into macOS defaults. Same keys as `bootstrap.settings.macos.keyboard`.
- `bootstrap.macos.trackpad` (`table`, deprecated): curated trackpad preferences that compile into macOS defaults.
- `bootstrap.macos.trackpad.tap_to_click` (`boolean`): enable tap to click for built-in and Bluetooth trackpads.
- `bootstrap.macos.trackpad.three_finger_drag` (`boolean`): enable three finger drag for built-in and Bluetooth trackpads.
- `bootstrap.macos.defaults` (`table`, deprecated): macOS user defaults to apply with `mise bootstrap macos defaults apply`, keyed by preferences domain (e.g. "com.apple.dock", "NSGlobalDomain").
- `bootstrap.macos.defaults.<key>` (`table`): defaults keys and their desired values for this domain.
- `bootstrap.macos.defaults.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): desired value, written with the matching `defaults write` type; arrays and tables become property list arrays and dictionaries.
- `bootstrap.macos.defaults.<key>.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): a property list value: boolean, integer, real, string, or an array or dictionary of these.
- `bootstrap.macos.defaults.<key>.<key>.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): a property list value: boolean, integer, real, string, or an array or dictionary of these.
- `bootstrap.macos.defaults.<key>.<key>.<key>.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): a property list value: boolean, integer, real, string, or an array or dictionary of these.
- `bootstrap.macos.defaults.<key>.<key>.<key>.<key>.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): a property list value: boolean, integer, real, string, or an array or dictionary of these.
- `bootstrap.macos.defaults_entries` (`table[]`, deprecated): deprecated: use [[bootstrap.settings.macos.defaults_entries]]. Same keys as `bootstrap.settings.macos.defaults_entries`.
- `bootstrap.macos.firewall` (`table`): macOS Application Firewall settings and per-application rules managed with `mise bootstrap firewall`.
- `bootstrap.macos.firewall.state` (`string`): turn the Application Firewall on or off. Choices: `"enabled"`, `"disabled"`. Default: `"enabled"`.
- `bootstrap.macos.firewall.block_all` (`boolean`): block all incoming connections except basic internet services such as DHCP and Bonjour; this also blocks sharing services such as Remote Login (SSH); unset leaves it as it is.
- `bootstrap.macos.firewall.stealth_mode` (`boolean`): stealth mode: do not answer ping or connection attempts to closed ports; unset leaves it as it is.
- `bootstrap.macos.firewall.allow_signed` (`boolean`): automatically allow built-in signed software to receive incoming connections; unset leaves it as it is.
- `bootstrap.macos.firewall.allow_signed_downloaded` (`boolean`): automatically allow downloaded signed software to receive incoming connections; unset leaves it as it is.
- `bootstrap.macos.firewall.allow_lockout` (`boolean`): apply settings that block incoming SSH over an SSH session. Default: `false`.
- `bootstrap.macos.firewall.apps` (`table`): applications keyed by absolute path (~/ is the user's home): allow, block, or absent to remove from the firewall's list; applications not listed are left alone.
- `bootstrap.macos.firewall.apps.<key>` (`"allow" | "block" | "absent"`)
- `bootstrap.macos.launchd` (`table`): macOS launchd bootstrap config.
- `bootstrap.macos.launchd.agents` (`table`): macOS user LaunchAgents to write and load with `mise bootstrap macos launchd-agents apply`.
- `bootstrap.macos.launchd.agents.<key>` (`table`): macOS LaunchAgent written to `~/Library/LaunchAgents/dev.mise.<name>.plist` and loaded for the current user.
- `bootstrap.macos.launchd.agents.<key>.skip` (`boolean`): leave this entry out, even if a lower config declares it: mise does nothing to what it names. Default: `false`.
- `bootstrap.macos.launchd.agents.<key>.program` (`string`): program path for ProgramArguments[0].
- `bootstrap.macos.launchd.agents.<key>.args` (`string[]`): additional ProgramArguments entries.
- `bootstrap.macos.launchd.agents.<key>.run_at_load` (`boolean`): write RunAtLoad. Default: `false`.
- `bootstrap.macos.launchd.agents.<key>.keep_alive` (`boolean`): write KeepAlive. Default: `false`.
- `bootstrap.macos.launchd.agents.<key>.keep_alive_on_failure` (`boolean`): write KeepAlive = { SuccessfulExit = false }, so launchd relaunches the job only after a failure; cannot be combined with keep_alive. Default: `false`.
- `bootstrap.macos.launchd.agents.<key>.keep_alive_crashed` (`boolean`): write KeepAlive = { Crashed = true }, so launchd relaunches the job only after a crash signal such as SIGSEGV or SIGABRT, not after an exit with an error; cannot be combined with keep_alive. Default: `false`.
- `bootstrap.macos.launchd.agents.<key>.keep_alive_path_state` (`table`): write KeepAlive = { PathState = { ... } }, keyed by absolute path (`~` and `~/` are expanded): `true` keeps the job running while the path exists, `false` while it does not; cannot be combined with keep_alive.
- `bootstrap.macos.launchd.agents.<key>.keep_alive_path_state.<key>` (`boolean`): true to keep the job running while this path exists, false while it does not.
- `bootstrap.macos.launchd.agents.<key>.start_interval` (`integer`): write StartInterval in seconds.
- `bootstrap.macos.launchd.agents.<key>.throttle_interval` (`integer`): write ThrottleInterval in seconds.
- `bootstrap.macos.launchd.agents.<key>.nice` (`integer`): write Nice, the niceness of the process, from -20 to 20.
- `bootstrap.macos.launchd.agents.<key>.process_type` (`string`): write ProcessType, the scheduling band launchd runs the job in. Choices: `"Background"`, `"Standard"`, `"Adaptive"`, `"Interactive"`.
- `bootstrap.macos.launchd.agents.<key>.low_priority_io` (`boolean`): write LowPriorityIO, so the job's disk I/O is throttled like background work without lowering its CPU priority. Default: `false`.
- `bootstrap.macos.launchd.agents.<key>.abandon_process_group` (`boolean`): write AbandonProcessGroup, so processes the job started in the background keep running after it exits instead of being killed with its process group. Default: `false`.
- `bootstrap.macos.launchd.agents.<key>.start_calendar_interval` (`table | table[]`): write one or more StartCalendarInterval schedules.
- `bootstrap.macos.launchd.agents.<key>.start_calendar_interval.minute` (`integer`): minute of the hour, 0-59; every minute when unset.
- `bootstrap.macos.launchd.agents.<key>.start_calendar_interval.hour` (`integer`): hour of the day, 0-23; every hour when unset.
- `bootstrap.macos.launchd.agents.<key>.start_calendar_interval.day` (`integer`): day of the month, 1-31; every day when unset.
- `bootstrap.macos.launchd.agents.<key>.start_calendar_interval.weekday` (`integer`): day of the week, 0-7, where 0 and 7 are Sunday; every day when unset.
- `bootstrap.macos.launchd.agents.<key>.start_calendar_interval.month` (`integer`): month of the year, 1-12; every month when unset.
- `bootstrap.macos.launchd.agents.<key>.start_on_mount` (`boolean`): write StartOnMount, so launchd starts the job every time a filesystem is mounted. Default: `false`.
- `bootstrap.macos.launchd.agents.<key>.queue_directories` (`string[]`): write QueueDirectories (absolute paths; `~` and `~/` are expanded).
- `bootstrap.macos.launchd.agents.<key>.launch_events` (`table`): write LaunchEvents, keyed by event stream, then event name, with launchd's case-sensitive property names.
- `bootstrap.macos.launchd.agents.<key>.launch_events.<key>` (`table`)
- `bootstrap.macos.launchd.agents.<key>.launch_events.<key>.<key>` (`table`)
- `bootstrap.macos.launchd.agents.<key>.launch_events.<key>.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): a property list value: boolean, integer, real, string, or an array or dictionary of these.
- `bootstrap.macos.launchd.agents.<key>.environment` (`table`): environment variables for EnvironmentVariables.
- `bootstrap.macos.launchd.agents.<key>.environment.<key>` (`string`): value of the environment variable.
- `bootstrap.macos.launchd.agents.<key>.working_directory` (`string`): write WorkingDirectory.
- `bootstrap.macos.launchd.agents.<key>.stdout_path` (`string`): write StandardOutPath.
- `bootstrap.macos.launchd.agents.<key>.stderr_path` (`string`): write StandardErrorPath.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits` (`table`): write SoftResourceLimits, the resource limits the program starts with and may raise up to the hard limits.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits.core` (`integer`): write Core, the largest core file in bytes.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits.cpu` (`integer`): write CPU, the CPU time in seconds.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits.data` (`integer`): write Data, the data segment size in bytes.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits.file_size` (`integer`): write FileSize, the largest file the program may create in bytes.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits.memory_lock` (`integer`): write MemoryLock, the memory the program may lock in bytes.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits.number_of_files` (`integer`): write NumberOfFiles, the open file descriptors; launchd starts agents with a soft limit of 256.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits.number_of_processes` (`integer`): write NumberOfProcesses, the processes the user may run.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits.resident_set_size` (`integer`): write ResidentSetSize, the resident memory in bytes.
- `bootstrap.macos.launchd.agents.<key>.soft_resource_limits.stack` (`integer`): write Stack, the stack size in bytes.
- `bootstrap.macos.launchd.agents.<key>.hard_resource_limits` (`table`): write HardResourceLimits, the ceilings the program cannot raise its soft limits above. Same keys as `bootstrap.macos.launchd.agents.<key>.soft_resource_limits`.
- `bootstrap.macos.launchd.agents.<key>.kickstart` (`boolean`): run `launchctl kickstart` after loading the job. Default: `false`.
- `bootstrap.macos.launchd.agents.<key>.restart_when` (`table`): hold a reload of the loaded job until a check passes. Same keys as `bootstrap.services.<key>.restart_when`.
- `bootstrap.macos.launchd.daemons` (`table`): macOS system LaunchDaemons to write and load with `mise bootstrap macos launchd-daemons apply`.
- `bootstrap.macos.launchd.daemons.<name>` (`table`): macOS LaunchDaemon written to `/Library/LaunchDaemons/dev.mise.<name>.plist` (root:wheel, 0644) and loaded into the system domain; it runs at boot without a login.
- `bootstrap.macos.launchd.daemons.<name>.user` (`string`): write UserName, the account the daemon runs as; root when unset.
- `bootstrap.macos.launchd.daemons.<name>.group` (`string`): write GroupName, the group the daemon runs as; the user's primary group when unset.
- `bootstrap.macos.launchd.daemons.<name>.requires_paths` (`string[]`): absolute paths that must all exist before mise installs and loads the daemon; until then it is reported as waiting and left alone, so a daemon whose program is not installed yet does not crash-loop.
- `bootstrap.macos.launchd.daemons.<name>.skip` (`boolean`): leave this entry out, even if a lower config declares it: mise does nothing to what it names. Default: `false`.
- `bootstrap.macos.launchd.daemons.<name>.program` (`string`): program path for ProgramArguments[0].
- `bootstrap.macos.launchd.daemons.<name>.args` (`string[]`): additional ProgramArguments entries.
- `bootstrap.macos.launchd.daemons.<name>.run_at_load` (`boolean`): write RunAtLoad. Default: `false`.
- `bootstrap.macos.launchd.daemons.<name>.keep_alive` (`boolean`): write KeepAlive. Default: `false`.
- `bootstrap.macos.launchd.daemons.<name>.keep_alive_on_failure` (`boolean`): write KeepAlive = { SuccessfulExit = false }, so launchd relaunches the job only after a failure; cannot be combined with keep_alive. Default: `false`.
- `bootstrap.macos.launchd.daemons.<name>.keep_alive_crashed` (`boolean`): write KeepAlive = { Crashed = true }, so launchd relaunches the job only after a crash signal such as SIGSEGV or SIGABRT, not after an exit with an error; cannot be combined with keep_alive. Default: `false`.
- `bootstrap.macos.launchd.daemons.<name>.keep_alive_path_state` (`table`): write KeepAlive = { PathState = { ... } }, keyed by absolute path (`~` is not expanded for a daemon): `true` keeps the job running while the path exists, `false` while it does not; cannot be combined with keep_alive.
- `bootstrap.macos.launchd.daemons.<name>.keep_alive_path_state.<key>` (`boolean`): true to keep the job running while this path exists, false while it does not.
- `bootstrap.macos.launchd.daemons.<name>.start_interval` (`integer`): write StartInterval in seconds.
- `bootstrap.macos.launchd.daemons.<name>.throttle_interval` (`integer`): write ThrottleInterval in seconds.
- `bootstrap.macos.launchd.daemons.<name>.nice` (`integer`): write Nice, the niceness of the process, from -20 to 20.
- `bootstrap.macos.launchd.daemons.<name>.process_type` (`string`): write ProcessType, the scheduling band launchd runs the job in. Choices: `"Background"`, `"Standard"`, `"Adaptive"`, `"Interactive"`.
- `bootstrap.macos.launchd.daemons.<name>.low_priority_io` (`boolean`): write LowPriorityIO, so the job's disk I/O is throttled like background work without lowering its CPU priority. Default: `false`.
- `bootstrap.macos.launchd.daemons.<name>.abandon_process_group` (`boolean`): write AbandonProcessGroup, so processes the job started in the background keep running after it exits instead of being killed with its process group. Default: `false`.
- `bootstrap.macos.launchd.daemons.<name>.start_calendar_interval` (`table | table[]`): write one or more StartCalendarInterval schedules. Same keys as `bootstrap.macos.launchd.agents.<key>.start_calendar_interval`.
- `bootstrap.macos.launchd.daemons.<name>.start_on_mount` (`boolean`): write StartOnMount, so launchd starts the job every time a filesystem is mounted. Default: `false`.
- `bootstrap.macos.launchd.daemons.<name>.queue_directories` (`string[]`): write QueueDirectories (absolute paths; `~` is not expanded for a daemon).
- `bootstrap.macos.launchd.daemons.<name>.launch_events` (`table`): write LaunchEvents, keyed by event stream, then event name, with launchd's case-sensitive property names.
- `bootstrap.macos.launchd.daemons.<name>.launch_events.<key>` (`table`)
- `bootstrap.macos.launchd.daemons.<name>.launch_events.<key>.<key>` (`table`)
- `bootstrap.macos.launchd.daemons.<name>.launch_events.<key>.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): a property list value: boolean, integer, real, string, or an array or dictionary of these.
- `bootstrap.macos.launchd.daemons.<name>.environment` (`table`): environment variables for EnvironmentVariables.
- `bootstrap.macos.launchd.daemons.<name>.environment.<key>` (`string`): value of the environment variable.
- `bootstrap.macos.launchd.daemons.<name>.working_directory` (`string`): write WorkingDirectory.
- `bootstrap.macos.launchd.daemons.<name>.stdout_path` (`string`): write StandardOutPath.
- `bootstrap.macos.launchd.daemons.<name>.stderr_path` (`string`): write StandardErrorPath.
- `bootstrap.macos.launchd.daemons.<name>.soft_resource_limits` (`table`): write SoftResourceLimits, the resource limits the program starts with and may raise up to the hard limits. Same keys as `bootstrap.macos.launchd.agents.<key>.soft_resource_limits`.
- `bootstrap.macos.launchd.daemons.<name>.hard_resource_limits` (`table`): write HardResourceLimits, the ceilings the program cannot raise its soft limits above. Same keys as `bootstrap.macos.launchd.agents.<key>.soft_resource_limits`.
- `bootstrap.macos.launchd.daemons.<name>.kickstart` (`boolean`): run `launchctl kickstart` after loading the job. Default: `false`.
- `bootstrap.macos.launchd.daemons.<name>.restart_when` (`table`): hold a reload of the loaded job until a check passes. Same keys as `bootstrap.services.<key>.restart_when`.
- `bootstrap.macos.login_items` (`table`, deprecated): deprecated: use [bootstrap.settings.macos.login_items].
- `bootstrap.macos.login_items.apps` (`string[]`): application bundles to open at login: absolute or `~/` paths ending in `.app`.
- `bootstrap.macos.login_items.exclusive` (`boolean`): also remove login items that are not declared (default: false, so apps that register themselves are left alone).
- `bootstrap.linux` (`table`): Linux-specific bootstrap config.
- `bootstrap.linux.firewall` (`table`): Linux host firewall policy and rules managed with `mise bootstrap firewall`.
- `bootstrap.linux.firewall.backend` (`string`): firewall backend; auto reuses managed or active host infrastructure. Choices: `"auto"`, `"ufw"`, `"firewalld"`, `"nftables"`. Default: `"auto"`.
- `bootstrap.linux.firewall.state` (`string`): desired lifecycle of mise-managed firewall state. Choices: `"enabled"`, `"disabled"`, `"absent"`. Default: `"enabled"`.
- `bootstrap.linux.firewall.default_incoming` (`string`): default action for incoming traffic. Choices: `"allow"`, `"deny"`, `"reject"`. Default: `"deny"`.
- `bootstrap.linux.firewall.default_outgoing` (`string`): default action for outgoing traffic. Choices: `"allow"`, `"deny"`, `"reject"`. Default: `"allow"`.
- `bootstrap.linux.firewall.exclusive` (`boolean`): treat the declared rules as the complete owned ruleset; UFW reset also removes unrelated UFW rules. Default: `false`.
- `bootstrap.linux.firewall.allow_lockout` (`boolean`): allow default-deny or reject over SSH without a rule covering the connected peer. Default: `false`.
- `bootstrap.linux.firewall.rules` (`table[]`): named firewall rules reconciled without deleting undeclared managed rules.
- `bootstrap.linux.firewall.rules[].name` (`string`): stable managed rule identifier.
- `bootstrap.linux.firewall.rules[].state` (`string`): present adds the rule; absent removes a rule mise added earlier. Choices: `"present"`, `"absent"`. Default: `"present"`.
- `bootstrap.linux.firewall.rules[].direction` (`string`): traffic direction the rule matches. Choices: `"incoming"`, `"outgoing"`. Default: `"incoming"`.
- `bootstrap.linux.firewall.rules[].action` (`string`): what to do with matching traffic; limit needs incoming TCP and is not available on firewalld. Choices: `"allow"`, `"limit"`, `"deny"`, `"reject"`. Default: `"allow"`.
- `bootstrap.linux.firewall.rules[].port` (`integer | string`): single port number or inclusive range.
- `bootstrap.linux.firewall.rules[].protocol` (`string`): protocol to match; any when unset, and UFW supports only tcp and udp. Choices: `"tcp"`, `"udp"`, `"sctp"`, `"dccp"`.
- `bootstrap.linux.firewall.rules[].source` (`string`): source IPv4 or IPv6 CIDR network.
- `bootstrap.linux.firewall.rules[].destination` (`string`): destination IPv4 or IPv6 CIDR network.
- `bootstrap.linux.firewall.rules[].interface` (`string`): network interface (nftables and UFW only).
- `bootstrap.linux.systemd` (`table`): systemd user service and timer bootstrap config.
- `bootstrap.linux.systemd.units` (`table`): systemd user services and timers to write and start with `mise bootstrap linux systemd-units apply`.
- `bootstrap.linux.systemd.units.<key>` (`table`): systemd user unit written to `~/.config/systemd/user/dev.mise.<name>.service`, or .timer when it sets a timer key.
- `bootstrap.linux.systemd.units.<key>.skip` (`boolean`): leave this entry out, even if a lower config declares it: mise does nothing to what it names. Default: `false`.
- `bootstrap.linux.systemd.units.<key>.description` (`string`): write Description in the [Unit] section.
- `bootstrap.linux.systemd.units.<key>.after` (`string[]`): write After dependencies in the [Unit] section.
- `bootstrap.linux.systemd.units.<key>.wants` (`string[]`): write Wants dependencies in the [Unit] section.
- `bootstrap.linux.systemd.units.<key>.requires` (`string[]`): write Requires dependencies in the [Unit] section.
- `bootstrap.linux.systemd.units.<key>.before` (`string[]`): write Before ordering in the [Unit] section.
- `bootstrap.linux.systemd.units.<key>.binds_to` (`string[]`): write BindsTo dependencies in the [Unit] section.
- `bootstrap.linux.systemd.units.<key>.part_of` (`string[]`): write PartOf dependencies in the [Unit] section.
- `bootstrap.linux.systemd.units.<key>.conflicts` (`string[]`): write Conflicts dependencies in the [Unit] section.
- `bootstrap.linux.systemd.units.<key>.exec_start_pre` (`string[]`): write one ExecStartPre entry per command in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.exec_start` (`string`): write ExecStart in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.exec_start_post` (`string[]`): write one ExecStartPost entry per command in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.type` (`string`): write Type in the [Service] section. Choices: `"simple"`, `"exec"`, `"forking"`, `"oneshot"`, `"dbus"`, `"notify"`, `"notify-reload"`, `"idle"`.
- `bootstrap.linux.systemd.units.<key>.remain_after_exit` (`boolean`): write RemainAfterExit in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.exec_stop` (`string`): write ExecStop in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.exec_stop_post` (`string[]`): write one ExecStopPost entry per command in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.timeout_start_sec` (`string`): write TimeoutStartSec in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.timeout_stop_sec` (`string`): write TimeoutStopSec in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.no_new_privileges` (`boolean`): write NoNewPrivileges in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.private_tmp` (`boolean`): write PrivateTmp in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.environment` (`table`): environment variables for Environment entries.
- `bootstrap.linux.systemd.units.<key>.environment.<key>` (`string`): value of the environment variable.
- `bootstrap.linux.systemd.units.<key>.environment_file` (`string[]`): write one EnvironmentFile entry per path in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.nice` (`integer`): write Nice in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.umask` (`string`): write UMask in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.working_directory` (`string`): write WorkingDirectory in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.restart` (`string`): write Restart in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.restart_sec` (`string`): write RestartSec in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.standard_output` (`string`): write StandardOutput in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.standard_error` (`string`): write StandardError in the [Service] section.
- `bootstrap.linux.systemd.units.<key>.on_boot_sec` (`string`): write OnBootSec in the [Timer] section.
- `bootstrap.linux.systemd.units.<key>.on_unit_active_sec` (`string`): write OnUnitActiveSec in the [Timer] section.
- `bootstrap.linux.systemd.units.<key>.on_unit_inactive_sec` (`string`): write OnUnitInactiveSec in the [Timer] section.
- `bootstrap.linux.systemd.units.<key>.on_calendar` (`string`): write OnCalendar in the [Timer] section.
- `bootstrap.linux.systemd.units.<key>.randomized_delay_sec` (`string`): write RandomizedDelaySec in the [Timer] section.
- `bootstrap.linux.systemd.units.<key>.accuracy_sec` (`string`): write AccuracySec in the [Timer] section.
- `bootstrap.linux.systemd.units.<key>.persistent` (`boolean`): write Persistent in the [Timer] section.
- `bootstrap.linux.systemd.units.<key>.unit` (`string`): write Unit in the [Timer] section.
- `bootstrap.linux.systemd.units.<key>.start` (`boolean`): restart the unit after writing it; when false, stop the unit after writing it. Default: `true`.
- `bootstrap.linux.systemd.units.<key>.restart_when` (`table`): hold a restart or stop of the active unit until a check passes; services only. Same keys as `bootstrap.services.<key>.restart_when`.
- `bootstrap.linux.systemd.units.<key>.wanted_by` (`string[]`): write WantedBy entries in the [Install] section and enable the unit; an empty array disables previous enablement.
- `bootstrap.linux.systemd.units.<key>.state` (`string`): present writes and manages the unit; absent stops, disables, and removes both `dev.mise.<name>.service` and `dev.mise.<name>.timer`. Choices: `"present"`, `"absent"`. Default: `"present"`.
- `bootstrap.user` (`table`): current-user bootstrap settings.
- `bootstrap.user.login_shell` (`string`): current user's desired login shell, applied with `chsh -s`; an absolute path or a bare shell name resolved after packages are installed; may be a template.
- `bootstrap.apt` (`table`): apt-specific bootstrap package config.
- `bootstrap.apt.sources` (`table`): apt repositories added before apt packages are installed, keyed by a name used in the files mise writes.
- `bootstrap.apt.sources.<key>` (`table`): apt source: a Launchpad PPA, or repository URIs with the key that signs them.
- `bootstrap.apt.sources.<key>.ppa` (`string`): Launchpad PPA as owner/archive, such as git-core/ppa; added on Ubuntu and Ubuntu-based releases only.
- `bootstrap.apt.sources.<key>.uris` (`string`): repository URL(s), space-separated.
- `bootstrap.apt.sources.<key>.suites` (`string`): suite(s), space-separated; defaults to the release codename.
- `bootstrap.apt.sources.<key>.components` (`string`): component(s), space-separated; defaults to main, or none when suites is a path ending in /.
- `bootstrap.apt.sources.<key>.architectures` (`string`): architecture(s) to fetch, space-separated.
- `bootstrap.apt.sources.<key>.key` (`string`): http(s) URL of the repository's signing key, armored or binary.
- `bootstrap.apt.sources.<key>.fingerprint` (`string | string[]`): full primary key fingerprint(s) the signing key must have; required with key.
- `bootstrap.apt.sources.<key>.state` (`string`): present (the default) or absent; absent removes the source file mise wrote for this entry, and a deleted entry leaves it in place. Choices: `"present"`, `"absent"`.
- `bootstrap.dnf` (`table`): dnf-specific bootstrap package config.
- `bootstrap.dnf.repos` (`table`): dnf repositories enabled before dnf packages are installed, keyed by a name for the entry.
- `bootstrap.dnf.repos.<key>` (`table`): dnf repository to enable, given as a COPR project.
- `bootstrap.dnf.repos.<key>.copr` (`string`): COPR project as owner/project or @group/project, such as scottames/ghostty; enabled as dnf copr enable would.
- `bootstrap.brew` (`table`): Homebrew-specific bootstrap package config.
- `bootstrap.brew.adopt` (`boolean`): adopt existing app artifacts by default for configured brew-cask packages.
- `bootstrap.brew.homebrew_metadata` (`boolean`): write Homebrew's cask metadata after mise installs a brew-cask package, so `brew upgrade` and `brew outdated` manage it afterwards.
- `bootstrap.brew.taps` (`table`): Homebrew tap names mapped to custom git URLs.
- `bootstrap.brew.taps.<key>` (`string`): git URL of the tap's GitHub repository, used instead of `https://github.com/<owner>/homebrew-<tap>.git`.
- `bootstrap.hooks` (`table`): commands to run before and after bootstrap phases.
- `bootstrap.hooks.pre-packages` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre-packages.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre-packages.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre-packages.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre_packages` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre_packages.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre_packages.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre_packages.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post-packages` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post-packages.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post-packages.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post-packages.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post_packages` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post_packages.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post_packages.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post_packages.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre-repos` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre-repos.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre-repos.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre-repos.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre_repos` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre_repos.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre_repos.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre_repos.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post-repos` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post-repos.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post-repos.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post-repos.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post_repos` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post_repos.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post_repos.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post_repos.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre-dotfiles` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre-dotfiles.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre-dotfiles.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre-dotfiles.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre_dotfiles` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre_dotfiles.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre_dotfiles.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre_dotfiles.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post-dotfiles` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post-dotfiles.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post-dotfiles.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post-dotfiles.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post_dotfiles` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post_dotfiles.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post_dotfiles.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post_dotfiles.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre-defaults` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre-defaults.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre-defaults.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre-defaults.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre_defaults` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre_defaults.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre_defaults.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre_defaults.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post-defaults` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post-defaults.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post-defaults.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post-defaults.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post_defaults` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post_defaults.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post_defaults.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post_defaults.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre-user` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre-user.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre-user.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre-user.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre_user` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre_user.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre_user.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre_user.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post-user` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post-user.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post-user.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post-user.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post_user` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post_user.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post_user.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post_user.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre-tools` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre-tools.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre-tools.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre-tools.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.pre_tools` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.pre_tools.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.pre_tools.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.pre_tools.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post-tools` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post-tools.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post-tools.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post-tools.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.post_tools` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.post_tools.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.post_tools.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.post_tools.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.hooks.final` (`string | string[] | table`): command or commands to run for a bootstrap phase.
- `bootstrap.hooks.final.run` (`string | string[]`): shell command or commands to run in order, with the default inline shell; Tera templates are rendered first.
- `bootstrap.hooks.final.run_windows` (`string | string[]`): shell command or commands to run instead of `run` on Windows; set alone, the hook does nothing on other platforms.
- `bootstrap.hooks.final.description` (`string`): what `mise bootstrap` prints instead of the command; `--verbose` and `--dry-run` print the command.
- `bootstrap.mise_shell_activate` (`table`): declarative mise shell activation snippets, applied with `mise bootstrap mise-shell-activate apply`.
- `bootstrap.mise_shell_activate.bash` (`boolean | string | table`): manage the activation blocks in ~/.bash_profile (shims) and ~/.bashrc (activate); a mode applies to both files. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.bash.enabled` (`boolean`): whether to manage the activation block.
- `bootstrap.mise_shell_activate.bash.mode` (`string`): activation mode; defaults according to the target. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.zsh` (`boolean | string | table`): manage the activation blocks in ~/.zprofile (shims) and ~/.zshrc (activate); a mode applies to both files, and ~/.zshenv is never written. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.zsh.enabled` (`boolean`): whether to manage the activation block.
- `bootstrap.mise_shell_activate.zsh.mode` (`string`): activation mode; defaults according to the target. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.fish` (`boolean | string | table`): manage the activation block in ~/.config/fish/config.fish; activate by default, and auto activates interactive shells and uses shims otherwise. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.fish.enabled` (`boolean`): whether to manage the activation block.
- `bootstrap.mise_shell_activate.fish.mode` (`string`): activation mode; defaults according to the target. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.bash_profile` (`boolean | string | table`): manage the activation block in ~/.bash_profile; shims by default. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.bash_profile.enabled` (`boolean`): whether to manage the activation block.
- `bootstrap.mise_shell_activate.bash_profile.mode` (`string`): activation mode; defaults according to the target. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.bashrc` (`boolean | string | table`): manage the activation block in ~/.bashrc; activate by default. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.bashrc.enabled` (`boolean`): whether to manage the activation block.
- `bootstrap.mise_shell_activate.bashrc.mode` (`string`): activation mode; defaults according to the target. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.zshenv` (`boolean | string | table`): manage the activation block in ~/.zshenv, which zsh reads for every script; shims by default. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.zshenv.enabled` (`boolean`): whether to manage the activation block.
- `bootstrap.mise_shell_activate.zshenv.mode` (`string`): activation mode; defaults according to the target. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.zprofile` (`boolean | string | table`): manage the activation block in ~/.zprofile; shims by default. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.zprofile.enabled` (`boolean`): whether to manage the activation block.
- `bootstrap.mise_shell_activate.zprofile.mode` (`string`): activation mode; defaults according to the target. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.zshrc` (`boolean | string | table`): manage the activation block in ~/.zshrc; activate by default. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.mise_shell_activate.zshrc.enabled` (`boolean`): whether to manage the activation block.
- `bootstrap.mise_shell_activate.zshrc.mode` (`string`): activation mode; defaults according to the target. Choices: `"activate"`, `"shims"`, `"auto"`.
- `bootstrap.secrets` (`table`): sensitive bootstrap inputs read from environment variables, keyed by secret name.
- `bootstrap.secrets.<key>` (`string | table`): environment variable that provides this secret's value.
- `bootstrap.secrets.<key>.env` (`string`): environment variable that provides this secret's value.
- `bootstrap.secrets.<key>.description` (`string`): human-readable description shown in status output and prompts.
- `bootstrap.secrets.<key>.allow_empty` (`boolean`): accept an empty value; empty values are rejected by default. Default: `false`.
- `bootstrap.secrets.<key>.fnox` (`string`): name of a fnox secret to fetch with `fnox get` when the environment variable is unset, or is
empty without `allow_empty`; fnox runs only when a template needs the value.
- `bootstrap.secrets.<key>.fnox_profile` (`string`): fnox profile for `fnox`; defaults to FNOX_PROFILE, then "default".
- `bootstrap.groups` (`table`): Linux groups that bootstrap creates or removes, keyed by group name.
- `bootstrap.groups.<key>` (`table`): local Linux or macOS group that bootstrap creates, updates, or removes.
- `bootstrap.groups.<key>.state` (`string`): whether the group should exist. Choices: `"present"`, `"absent"`. Default: `"present"`.
- `bootstrap.groups.<key>.gid` (`integer`): numeric group ID; required to create a group on macOS.
- `bootstrap.groups.<key>.system` (`boolean`): create a system group. Default: `false`.
- `bootstrap.users` (`table`): Linux users that bootstrap creates or removes, keyed by user name.
- `bootstrap.users.<key>` (`table`): local Linux or macOS user that bootstrap creates, updates, or removes.
- `bootstrap.users.<key>.state` (`string`): whether the user should exist. Choices: `"present"`, `"absent"`. Default: `"present"`.
- `bootstrap.users.<key>.uid` (`integer`): numeric user ID; required to create a user on macOS.
- `bootstrap.users.<key>.group` (`string`): primary group; required for a present user.
- `bootstrap.users.<key>.groups` (`string[]`): supplementary groups.
- `bootstrap.users.<key>.exclusive_groups` (`boolean`): remove the user from supplementary groups not listed in groups. Default: `false`.
- `bootstrap.users.<key>.home` (`string`): home directory; an absolute path without '..', ':', CR or LF.
- `bootstrap.users.<key>.shell` (`string`): login shell; an absolute path without '..', ':', CR or LF.
- `bootstrap.users.<key>.comment` (`string`): comment (GECOS) field, or RealName on macOS, without ':', CR or LF.
- `bootstrap.users.<key>.system` (`boolean`): create a system user. Default: `false`.
- `bootstrap.users.<key>.create_home` (`boolean`): create the home directory.
- `bootstrap.users.<key>.move_home` (`boolean`): move the existing home directory to home. Default: `false`.
- `bootstrap.users.<key>.remove_home` (`boolean`): remove the home directory when removing the user. Default: `false`.
- `bootstrap.users.<key>.hidden` (`boolean`): hide the user from the macOS login window and user lists (IsHidden); macOS only.
- `bootstrap.users.<key>.subuids` (`table`): the user's only sub-UID range in /etc/subuid, for rootless containers; Linux only.
- `bootstrap.users.<key>.subuids.start` (`integer`): first ID of the range.
- `bootstrap.users.<key>.subuids.count` (`integer`): number of IDs in the range.
- `bootstrap.users.<key>.subgids` (`table`): the user's only sub-GID range in /etc/subgid, for rootless containers; Linux only.
- `bootstrap.users.<key>.subgids.start` (`integer`): first ID of the range.
- `bootstrap.users.<key>.subgids.count` (`integer`): number of IDs in the range.
- `bootstrap.users.<key>.linger` (`boolean`): keep the user's systemd user manager running from boot, without a login session; Linux only.
- `bootstrap.ssh` (`table`): SSH trust: the keys that may log in as each user, and the current user's client Host entries.
- `bootstrap.ssh.authorized_keys` (`table`): the public keys that may log in as each user, keyed by user name; written to that user's ~/.ssh/authorized_keys.
- `bootstrap.ssh.authorized_keys.<key>` (`table`): the public keys that may log in as one user.
- `bootstrap.ssh.authorized_keys.<key>.keys` (`string[]`): authorized_keys lines: optional options, the key type, the base64 key and an optional comment.
- `bootstrap.ssh.authorized_keys.<key>.key_files` (`string[]`): files of authorized_keys lines, such as .pub files, relative to the declaring config file or starting with ~/; blank lines and # comments are skipped.
- `bootstrap.ssh.authorized_keys.<key>.mode` (`"ensure" | "exact"`): "ensure" adds the declared keys and keeps the others; "exact" writes only the declared keys and removes every other one, after a backup.
- `bootstrap.ssh.authorized_keys.<key>.os` (`string | string[]`): OS or OS/arch selectors; entries on other platforms are skipped.
- `bootstrap.ssh.hardware_keys` (`table`): an SSH key each user holds in this machine's hardware, keyed by user name: the Secure Enclave on macOS, the TPM on Linux; created when missing, never replaced or deleted.
- `bootstrap.ssh.hardware_keys.<key>` (`table`): an SSH key one user holds in this machine's hardware.
- `bootstrap.ssh.hardware_keys.<key>.name` (`string`): file name of the key in the user's ~/.ssh; the public key is this name with .pub. Default: `"id_hardware"`.
- `bootstrap.ssh.hardware_keys.<key>.os` (`string | string[]`): OS or OS/arch selectors; entries on other platforms are skipped.
- `bootstrap.ssh.config` (`table`): Host entries mise keeps in a marked region of the current user's ~/.ssh/config, keyed by the Host pattern, such as "*" or "ci-* !ci-old".
- `bootstrap.ssh.config.<key>` (`table`): one Host entry in ~/.ssh/config.
- `bootstrap.ssh.config.<key>.hostname` (`string`): HostName: the real host name or address to connect to.
- `bootstrap.ssh.config.<key>.user` (`string`): User: the user to log in as.
- `bootstrap.ssh.config.<key>.port` (`integer`): Port: the port to connect to.
- `bootstrap.ssh.config.<key>.identity_agent` (`string`): IdentityAgent: the agent socket to use, such as ~/.ssh/tpm-agent.sock; "secretive" and "1password" name those apps' macOS sockets, and "none" turns the agent off.
- `bootstrap.ssh.config.<key>.identity_file` (`string`): IdentityFile: the key to offer; for a key held by an agent, the .pub file picks it.
- `bootstrap.ssh.config.<key>.identities_only` (`boolean`): IdentitiesOnly: offer only the configured identity, not every key the agent holds.
- `bootstrap.ssh.config.<key>.security_key_provider` (`string`): SecurityKeyProvider: the library that reaches a security key; /usr/lib/ssh-keychain.dylib is the Mac's Secure Enclave.
- `bootstrap.ssh.config.<key>.os` (`string | string[]`): OS or OS/arch selectors; entries on other platforms are skipped.
- `bootstrap.tools` (`table`): tools that mise bootstrap installs as another account, keyed by account name.
- `bootstrap.tools.<account>` (`table`): tools that mise bootstrap installs as another account, with that account's home and environment.
- `bootstrap.tools.<account>.tools` (`table`): tools to install for the account, keyed by tool name (options in brackets, as in "rust[profile=minimal]"); each value is a version or a list of versions.
- `bootstrap.tools.<account>.tools.<tool>` (`string | string[]`): a version, or a list of versions.
- `bootstrap.tools.<account>.env` (`table`): environment variables the install runs with, such as CARGO_HOME, RUSTUP_HOME or MISE_DATA_DIR; HOME, USER and LOGNAME come from the account and cannot be set, and SHELL (default /bin/sh) and PATH (default: a system path) can be.
- `bootstrap.tools.<account>.env.<NAME>` (`string`)
- `bootstrap.tools.<account>.mise` (`string`): absolute path of the mise executable the account runs, such as /usr/local/libexec/mise; defaults to the mise that runs bootstrap, which the account cannot run when it is under your home directory.
- `bootstrap.settings` (`table`): settings that mise bootstrap applies: the built-in git, host and macos, and each bootstrap settings plugin's, keyed by plugin name; which keys a plugin accepts is up to the plugin.
- `bootstrap.settings.macos` (`table`): macOS preferences, written the way `defaults write` writes them; `macos` is built in, not a plugin.
- `bootstrap.settings.macos.dock` (`table`): Dock preferences (com.apple.dock).
- `bootstrap.settings.macos.dock.apps` (`string[]`): Pinned application paths in order; absolute or ~/ paths ending in .app. An empty array removes application tiles.
- `bootstrap.settings.macos.dock.autohide_delay` (`number`): delay before showing the Dock.
- `bootstrap.settings.macos.dock.autohide_time_modifier` (`number`): Dock autohide animation time modifier.
- `bootstrap.settings.macos.dock.autohide` (`boolean`): hide and show the Dock automatically.
- `bootstrap.settings.macos.dock.orientation` (`string`): Dock screen edge. Choices: `"bottom"`, `"left"`, `"right"`.
- `bootstrap.settings.macos.dock.tilesize` (`integer`): Dock icon size.
- `bootstrap.settings.macos.dock.magnification` (`boolean`): enable Dock magnification.
- `bootstrap.settings.macos.dock.largesize` (`integer`): Dock magnified icon size.
- `bootstrap.settings.macos.dock.show_recents` (`boolean`): show recent applications in the Dock.
- `bootstrap.settings.macos.dock.mru_spaces` (`boolean`): automatically rearrange Spaces based on most recent use.
- `bootstrap.settings.macos.finder` (`table`): Finder preferences (com.apple.finder).
- `bootstrap.settings.macos.finder.sort_folders_first` (`boolean`): keep folders first when sorting by name.
- `bootstrap.settings.macos.finder.save_new_documents_to_cloud` (`boolean`): save new documents to iCloud by default (applies globally to application save dialogs).
- `bootstrap.settings.macos.finder.show_all_files` (`boolean`): show hidden files in Finder.
- `bootstrap.settings.macos.finder.show_pathbar` (`boolean`): show the Finder path bar.
- `bootstrap.settings.macos.finder.show_status_bar` (`boolean`): show the Finder status bar.
- `bootstrap.settings.macos.finder.show_extensions_warning` (`boolean`): show the warning when changing file extensions.
- `bootstrap.settings.macos.finder.preferred_view_style` (`string`): Finder preferred view style. Choices: `"icon"`, `"list"`, `"column"`, `"gallery"`.
- `bootstrap.settings.macos.keyboard` (`table`): keyboard preferences.
- `bootstrap.settings.macos.keyboard.automatic_capitalization` (`boolean`): automatically capitalize words.
- `bootstrap.settings.macos.keyboard.automatic_spelling_correction` (`boolean`): automatically correct spelling.
- `bootstrap.settings.macos.keyboard.key_repeat` (`integer`): keyboard repeat interval.
- `bootstrap.settings.macos.keyboard.initial_key_repeat` (`integer`): delay before key repeat starts.
- `bootstrap.settings.macos.keyboard.press_and_hold` (`boolean`): enable press-and-hold accent picker.
- `bootstrap.settings.macos.keyboard.fn_state` (`boolean`): use F1, F2, etc. as standard function keys.
- `bootstrap.settings.macos.trackpad` (`table`): trackpad preferences.
- `bootstrap.settings.macos.trackpad.tap_to_click` (`boolean`): enable tap to click for built-in and Bluetooth trackpads.
- `bootstrap.settings.macos.trackpad.three_finger_drag` (`boolean`): enable three finger drag for built-in and Bluetooth trackpads.
- `bootstrap.settings.macos.defaults` (`table`): any preference, by domain and key.
- `bootstrap.settings.macos.defaults.<key>` (`table`): defaults keys and their desired values for this domain.
- `bootstrap.settings.macos.defaults.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): desired value, written with the matching `defaults write` type; arrays and tables become property list arrays and dictionaries.
- `bootstrap.settings.macos.defaults.<key>.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): a property list value: boolean, integer, real, string, or an array or dictionary of these.
- `bootstrap.settings.macos.defaults.<key>.<key>.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): a property list value: boolean, integer, real, string, or an array or dictionary of these.
- `bootstrap.settings.macos.defaults.<key>.<key>.<key>.<key>.<key>` (`boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | (boolean | integer | number | string | array | table)[] | table)[] | table)[] | table)[] | table`): a property list value: boolean, integer, real, string, or an array or dictionary of these.
- `bootstrap.settings.macos.defaults_entries` (`table[]`): Explicit macOS preferences with a selectable host scope.
- `bootstrap.settings.macos.defaults_entries[].domain` (`string`): preferences domain, such as "com.apple.dock" or "NSGlobalDomain"; -g and -globalDomain mean NSGlobalDomain.
- `bootstrap.settings.macos.defaults_entries[].key` (`string`): preference key within the domain.
- `bootstrap.settings.macos.defaults_entries[].host` (`string`): any writes the preference for every host; current writes it for this machine only, like defaults -currentHost. Choices: `"any"`, `"current"`. Default: `"any"`.
- `bootstrap.settings.macos.defaults_entries[].scope` (`string`): user writes the preference of the user running bootstrap; system writes the machine-wide preference in /Library/Preferences that every user reads, with sudo. Choices: `"user"`, `"system"`. Default: `"user"`.
- `bootstrap.settings.macos.defaults_entries[].path` (`string[]`): Dictionary keys below the preference key; omitted to replace the whole value.
- `bootstrap.settings.macos.defaults_entries[].value` (`boolean | number | string | array | table`): desired value, written with the matching property list type; replaces the selected value in full.
- `bootstrap.settings.macos.login_items` (`table`): applications to open at login (System Settings > General > Login Items & Extensions).
- `bootstrap.settings.macos.login_items.apps` (`string[]`): application bundles to open at login: absolute or `~/` paths ending in `.app`.
- `bootstrap.settings.macos.login_items.exclusive` (`boolean`): also remove login items that are not declared (default: false, so apps that register themselves are left alone).
- `bootstrap.settings.macos.power` (`table`): machine-wide power settings that `pmset -a` writes, keyed by pmset setting name, such as sleep = 0 or autorestart = true; mise writes only the values that differ, with sudo.
- `bootstrap.settings.macos.power.<key>` (`boolean | integer`): a pmset value: minutes or a number for sleep timers, or a boolean for an on/off setting, which mise writes as 1 or 0.
- `bootstrap.settings.macos.expect` (`table`): host state mise cannot set, because it needs a password or a person; status reports drift and apply fails with how to fix it by hand.
- `bootstrap.settings.macos.expect.filevault` (`boolean`): whether FileVault disk encryption is on, as `fdesetup status` reports it; false for a machine that must boot unattended.
- `bootstrap.settings.macos.expect.auto_login` (`boolean | string`): the user macOS logs in automatically at boot: a user name, true for the user running bootstrap, or false for none; a user also needs /etc/kcpassword, which macOS writes when the password is entered in System Settings.
- `bootstrap.settings.macos.expect.screen_lock` (`boolean`): whether the screen locks when the display sleeps or the screen saver starts, as `sysadminctl -screenLock status` reports it for the user running bootstrap (pull mode's `--user` account under `mise bootstrap pull`).
- `bootstrap.settings.macos.spotlight` (`table`): Spotlight, the machine-wide search index; set with sudo.
- `bootstrap.settings.macos.spotlight.indexing` (`boolean`): whether Spotlight indexes the mounted volumes, as `mdutil -a -i on|off` sets it; false stops `mds_stores` from indexing build output on a CI machine.
- `bootstrap.settings.host` (`table`): the machine's hostname and timezone, which mise sets with sudo at the start of `mise bootstrap`; `host` is built in, not a plugin.
- `bootstrap.settings.host.hostname` (`string`): the hostname, such as "elm" or "elm.example.com": set with hostnamectl on Linux, which also keeps the 127.0.1.1 line of /etc/hosts naming it, and as HostName and ComputerName with scutil on macOS, with its first label, such as "elm", as LocalHostName; a Tera template, so "{{ bootstrap.host.name }}" names a remote host after its inventory entry and leaves a local machine's hostname alone.
- `bootstrap.settings.host.timezone` (`string`): the timezone, an IANA name such as "UTC" or "Europe/Berlin": set with timedatectl on Linux and systemsetup on macOS; a Tera template.
- `bootstrap.settings.git` (`table`): global Git configuration that `git config --global` writes, by section, such as user.email or url."git@github.com:".insteadOf; `git` is built in, not a plugin.
- `bootstrap.settings.git.<key>` (`table`): a Git section, such as user.
- `bootstrap.settings.git.<key>.<key>` (`string | boolean | integer | string[] | boolean[] | integer[] | table`): a Git variable's value, such as user.email, or a subsection, such as url."git@github.com:".
- `bootstrap.settings.git.<key>.<key>.<key>` (`string | boolean | integer | string[] | boolean[] | integer[]`)
- `bootstrap.settings.<key>` (`table`, experimental): settings for the bootstrap settings plugin of this name.

## Examples

### `bootstrap`

```toml
# A machine, described: ~/.config/mise/config.toml, applied by `mise bootstrap`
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
```

### `bootstrap.files`

```toml
[bootstrap.files."/etc/ssh/sshd_config.d/10-hardening.conf"]
content = """
PermitRootLogin no
PasswordAuthentication no
"""
mode = "0644"
notify = ["sshd"]
os = "linux"
```

### `bootstrap.files.<key>`

```toml
[bootstrap.files."/etc/motd"]
source = "files/motd.tera"
template = true
owner = "root"
group = "root"
mode = "0644"
```

### `bootstrap.files.<key>.block`

```toml
[bootstrap.files."/etc/hosts"]
block = "127.0.0.1 dev.local"
id = "dev"
```

### `bootstrap.files.<key>.id`

```toml
[bootstrap.files."/etc/hosts"]
block = "127.0.0.1 dev.local"
id = "dev"
```

### `bootstrap.files.<key>.on_change`

```toml
[bootstrap.files."/etc/sysctl.d/99-inotify.conf"]
content = "fs.inotify.max_user_watches = 524288"
on_change = "sudo sysctl --system"
```

### `bootstrap.directories`

```toml
[bootstrap.directories."/srv/app"]
owner = "deploy"
group = "deploy"
mode = "0750"
```

### `bootstrap.directories.<key>`

```toml
[bootstrap.directories."/srv/app/cache"]
owner = "deploy"
mode = "0700"
phase = "post-packages"
```

### `bootstrap.directories.<key>.on_change`

```toml
[bootstrap.directories."/etc/udev/rules.d"]
on_change = ["sudo udevadm control --reload-rules", "sudo udevadm trigger"]
```

### `bootstrap.remote`

```toml
[bootstrap.remote]
source = "."
install_mise = true
exclude = ["node_modules", "target"]

[bootstrap.remote.hosts.build]
host = "build.example.com"
user = "deploy"
tags = ["ci"]
```

### `bootstrap.remote.hosts`

```toml
[bootstrap.remote.hosts.build]
host = "build.example.com"
user = "deploy"

[bootstrap.remote.hosts.staging]
host = "10.0.4.12"
user = "deploy"
port = 2222
tags = ["staging"]
```

### `bootstrap.remote.hosts.<key>`

```toml
[bootstrap.remote.hosts.build]
host = "build.example.com"
user = "deploy"
identity_file = "~/.ssh/id_ed25519"
ssh_options = ["StrictHostKeyChecking=accept-new"]
tags = ["ci"]
```

### `bootstrap.remote.hooks`

```toml
[bootstrap.remote.hooks]
pre-run = "gh variable set MACOS_SELF_HOSTED --body false"
post-run = { run = 'if [ "$MISE_BOOTSTRAP_REMOTE_OUTCOME" = success ]; then gh variable set MACOS_SELF_HOSTED --body true; fi', description = "Send jobs back to the self-hosted runners" }
```

### `bootstrap.remote.hooks.pre-run`

```toml
[bootstrap.remote.hooks]
pre-run = "gh variable set MACOS_SELF_HOSTED --body false"
```

### `bootstrap.remote.hooks.post-run`

```toml
[bootstrap.remote.hooks]
post-run = 'if [ "$MISE_BOOTSTRAP_REMOTE_OUTCOME" = success ]; then gh variable set MACOS_SELF_HOSTED --body true; fi'
```

### `bootstrap.remote.hooks.pre-host`

```toml
[bootstrap.remote.hooks]
pre-host = 'echo "starting $MISE_BOOTSTRAP_REMOTE_HOST"'
```

### `bootstrap.remote.hooks.post-host`

```toml
[bootstrap.remote.hooks]
post-host = 'echo "$MISE_BOOTSTRAP_REMOTE_HOST: $MISE_BOOTSTRAP_REMOTE_OUTCOME"'
```

### `bootstrap.remote.rollout`

```toml
[bootstrap.remote.rollout]
batch_size = 1
health_check = { local = "./scripts/runners-online.sh", timeout = "10m", interval = "15s" }
```

### `bootstrap.remote.rollout.health_check`

```toml
[bootstrap.remote.rollout]
health_check = { host = "launchctl print system/dev.mise.ci.actions-runner", timeout = "10m" }
```

### `bootstrap.services`

```toml
[bootstrap.services.sshd]
state = "running"
enabled = true

[bootstrap.services.notes-sync]
scope = "user"
command = "mise run sync-notes"
restart = "on-failure"
```

### `bootstrap.services.<key>`

```toml
[bootstrap.services.notes-sync]
scope = "user"
command = "mise run sync-notes"
description = "Sync notes"
working_directory = "~/notes"
environment = { RSYNC_RSH = "ssh" }
```

### `bootstrap.compose`

```toml
[bootstrap.compose.app]
project_dir = "/srv/app"
files = ["compose.yaml"]
depends_on = ["package:apt:docker.io", "service:docker"]
```

### `bootstrap.compose.<key>`

```toml
[bootstrap.compose.app]
project_dir = "/srv/app"
files = ["compose.yaml", "compose.prod.yaml"]
profiles = ["prod"]
oneshot = ["migrate"]
pull = "always"
```

### `bootstrap.plugins`

```toml
[bootstrap.plugins]
brew = "https://github.com/my-org/mise-package-plugin"
```

### `bootstrap.plugins.<name>.url`

```toml
[bootstrap.plugins.ps5-config]
url = "git::https://github.com/my-org/mise-plugins.git//ps5-config"
version = "0.3"
version_prefix = "ps5-config-v"
```

### `bootstrap.plugins.<name>.version`

```toml
[bootstrap.plugins.ps5-config]
url = "git::https://github.com/my-org/mise-plugins.git//ps5-config"
version = "0.3"
version_prefix = "ps5-config-v"
```

### `bootstrap.plugins.<name>.version_prefix`

```toml
[bootstrap.plugins.ps5-config]
url = "git::https://github.com/my-org/mise-plugins.git//ps5-config"
version = "0.3"
version_prefix = "ps5-config-v"
```

### `bootstrap.packages`

```toml
[bootstrap.packages]
"apt:libssl-dev" = "latest"
"brew:postgresql@16" = "16"
"brew-cask:visual-studio-code" = "latest"
"snap:code" = { channel = "latest/stable", classic = true }
```

### `bootstrap.packages.<key>`

```toml
[bootstrap.packages]
"brew:ripgrep" = "latest"

[bootstrap.packages."apt:postgresql-16"]
version = "16"
os = "linux"
```

### `bootstrap.packages.<key>.options`

```toml
[bootstrap.packages]
"brew:acme/tools/widget" = { options = ["with-extras"] }
```

### `bootstrap.packages.<key>.names`

```toml
[bootstrap.packages.openssl]
names = { apt = "libssl-dev", dnf = "openssl-devel" }
```

### `bootstrap.packages.<key>.names.<key>`

```toml
[bootstrap.packages.openssl]
names = { apt = "libssl-dev" }
```

### `bootstrap.repeat`

```toml
[bootstrap.repeat.runners]
for_each = "{{ bootstrap.host.vars.runners | default(value=1) }}"

[bootstrap.repeat.runners.directories."/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
owner = "ci"
```

### `bootstrap.repeat.<key>`

```toml
[bootstrap.repeat.runners]
for_each = "{{ bootstrap.host.vars.runners | default(value=1) }}"

[bootstrap.repeat.runners.directories."/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
owner = "ci"

[bootstrap.repeat.runners.macos.launchd.daemons."ci.runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
user = "ci"
program = "/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}/run.sh"
```

### `bootstrap.repeat.<key>.macos`

```toml
[bootstrap.repeat.runners]
for_each = 2

[bootstrap.repeat.runners.macos.launchd.daemons."ci.runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
user = "ci"
program = "/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}/run.sh"
```

### `bootstrap.repeat.<key>.macos.launchd`

```toml
[bootstrap.repeat.runners]
for_each = 2

[bootstrap.repeat.runners.macos.launchd.daemons."ci.runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
user = "ci"
program = "/opt/runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}/run.sh"
```

### `bootstrap.repeat.<key>.linux`

```toml
[bootstrap.repeat.workers]
for_each = 2

[bootstrap.repeat.workers.linux.systemd.units."worker-{{ repeat.item }}"]
exec_start = "/usr/local/bin/worker --id {{ repeat.item }}"
```

### `bootstrap.repeat.<key>.linux.systemd`

```toml
[bootstrap.repeat.workers]
for_each = 2

[bootstrap.repeat.workers.linux.systemd.units."worker-{{ repeat.item }}"]
exec_start = "/usr/local/bin/worker --id {{ repeat.item }}"
```

### `bootstrap.repos`

```toml
[bootstrap.repos."~/src/mise"]
url = "https://github.com/jdx/mise.git"
ref = "main"

[bootstrap.repos."~/src/linux"]
url = "https://github.com/torvalds/linux.git"
depth = 1
filter = "blob:none"
```

### `bootstrap.repos.<key>`

```toml
[bootstrap.repos."~/src/mise"]
url = "https://github.com/jdx/mise.git"
ref = "main"
submodules = true
```

### `bootstrap.macos`

```toml
[bootstrap.macos.launchd.agents.backup]
program = "/usr/local/bin/backup"
start_interval = 3600
```

### `bootstrap.macos.firewall`

```toml
[bootstrap.macos.firewall]
stealth_mode = true
allow_signed_downloaded = false

[bootstrap.macos.firewall.apps]
"/opt/homebrew/bin/node" = "allow"
"/Applications/Example.app" = "block"
```

### `bootstrap.macos.firewall.apps`

```toml
[bootstrap.macos.firewall.apps]
"/opt/homebrew/bin/node" = "allow"
"~/bin/dev-server" = "block"
"/Applications/Old.app" = "absent"
```

### `bootstrap.macos.launchd`

```toml
[bootstrap.macos.launchd.agents.backup]
program = "/usr/local/bin/backup"
args = ["--quiet"]
start_calendar_interval = { hour = 2, minute = 30 }
```

### `bootstrap.macos.launchd.agents`

```toml
[bootstrap.macos.launchd.agents.sync]
program = "/usr/local/bin/sync-notes"
run_at_load = true
start_interval = 3600
```

### `bootstrap.macos.launchd.agents.<key>`

```toml
[bootstrap.macos.launchd.agents.backup]
program = "/usr/local/bin/backup"
args = ["--quiet"]
start_calendar_interval = { hour = 2, minute = 30 }
stdout_path = "~/Library/Logs/backup.log"
stderr_path = "~/Library/Logs/backup.err"
```

### `bootstrap.macos.launchd.agents.<key>.start_calendar_interval`

```toml
# Every Monday at 02:30
[bootstrap.macos.launchd.agents.backup]
program = "/usr/local/bin/backup"

[bootstrap.macos.launchd.agents.backup.start_calendar_interval]
weekday = 1
hour = 2
minute = 30
```

### `bootstrap.macos.launchd.daemons`

```toml
[bootstrap.macos.launchd.daemons.runner]
user = "_runner"
program = "/opt/runner/run.sh"
run_at_load = true
keep_alive = true
```

### `bootstrap.macos.launchd.daemons.<name>`

```toml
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
```

### `bootstrap.linux`

```toml
[bootstrap.linux.firewall]
default_incoming = "deny"

[[bootstrap.linux.firewall.rules]]
name = "ssh"
port = 22
protocol = "tcp"

[bootstrap.linux.systemd.units.sync-notes]
exec_start = "/usr/bin/rsync -a %h/notes /mnt/backup"
on_calendar = "daily"
```

### `bootstrap.linux.firewall`

```toml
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
```

### `bootstrap.linux.firewall.rules`

```toml
[[bootstrap.linux.firewall.rules]]
name = "postgres-from-vpn"
port = 5432
protocol = "tcp"
source = "10.8.0.0/24"
```

### `bootstrap.linux.systemd`

```toml
[bootstrap.linux.systemd.units.sync-notes]
description = "Sync notes"
exec_start = "/usr/bin/rsync -a %h/notes /mnt/backup"
on_calendar = "daily"
persistent = true
```

### `bootstrap.linux.systemd.units`

```toml
[bootstrap.linux.systemd.units.sync-notes]
exec_start = "/usr/bin/rsync -a %h/notes /mnt/backup"
type = "oneshot"
on_calendar = "daily"
```

### `bootstrap.linux.systemd.units.<key>`

```toml
[bootstrap.linux.systemd.units.sync-notes]
description = "Sync notes"
type = "oneshot"
exec_start = "/usr/bin/rsync -a %h/notes /mnt/backup"
on_calendar = "daily"
persistent = true
```

### `bootstrap.user`

```toml
[bootstrap.user]
login_shell = "zsh"
```

### `bootstrap.user.login_shell`

```toml
[bootstrap.user]
login_shell = "zsh"
```

### `bootstrap.apt`

```toml
[bootstrap.apt.sources.docker]
uris = "https://download.docker.com/linux/ubuntu"
suites = "noble"
components = "stable"
key = "https://download.docker.com/linux/ubuntu/gpg"
fingerprint = "9DC858229FC7DD38854AE2D88D81803C0EBFCD88"

[bootstrap.packages]
"apt:docker-ce" = "latest"
```

### `bootstrap.apt.sources`

```toml
[bootstrap.apt.sources.git]
ppa = "git-core/ppa"
```

### `bootstrap.apt.sources.<key>`

```toml
[bootstrap.apt.sources.docker]
uris = "https://download.docker.com/linux/ubuntu"
suites = "noble"
components = "stable"
key = "https://download.docker.com/linux/ubuntu/gpg"
fingerprint = "9DC858229FC7DD38854AE2D88D81803C0EBFCD88"
```

### `bootstrap.dnf`

```toml
[bootstrap.dnf.repos.ghostty]
copr = "scottames/ghostty"

[bootstrap.packages]
"dnf:ghostty" = "latest"
```

### `bootstrap.dnf.repos`

```toml
[bootstrap.dnf.repos.ghostty]
copr = "scottames/ghostty"
```

### `bootstrap.dnf.repos.<key>`

```toml
[bootstrap.dnf.repos.ghostty]
copr = "scottames/ghostty"
```

### `bootstrap.brew`

```toml
[bootstrap.brew]
adopt = true

[bootstrap.brew.taps]
my-org = "https://github.com/my-org/homebrew-tools.git"
```

### `bootstrap.brew.taps`

```toml
[bootstrap.brew.taps]
my-org = "https://github.com/my-org/homebrew-tools.git"
```

### `bootstrap.hooks`

```toml
[bootstrap.hooks]
pre-packages = "echo starting"
post-tools = ["mise run build", "mise run test"]
final = { run = "echo finished" }
```

### `bootstrap.mise_shell_activate`

```toml
[bootstrap.mise_shell_activate]
zsh = true                 # `mise activate` in ~/.zshrc, shims in ~/.zprofile
fish = "auto"              # activation at the prompt, shims in scripts
bash = { enabled = true, mode = "shims" }
```

### `bootstrap.secrets`

```toml
[bootstrap.secrets]
GITHUB_TOKEN = "GITHUB_TOKEN"

[bootstrap.secrets.NPM_TOKEN]
env = "NPM_TOKEN"
description = "Token for the private registry"
```

### `bootstrap.secrets.<key>.fnox_profile`

```toml
[bootstrap.secrets.NPM_TOKEN]
env = "NPM_TOKEN"
fnox = "NPM_TOKEN"
fnox_profile = "prod"
```

### `bootstrap.groups`

```toml
[bootstrap.groups.deploy]
gid = 1500
```

### `bootstrap.groups.<key>`

```toml
[bootstrap.groups.deploy]
gid = 1500
system = false
```

### `bootstrap.users`

```toml
[bootstrap.users.deploy]
group = "deploy"
groups = ["docker", "sudo"]
shell = "/bin/zsh"
home = "/home/deploy"
create_home = true
```

### `bootstrap.users.<key>`

```toml
[bootstrap.users.deploy]
uid = 1500
group = "deploy"
groups = ["docker"]
comment = "Deploy user"
```

### `bootstrap.ssh`

```toml
[bootstrap.ssh.authorized_keys.jdx]
mode = "exact"
key_files = ["keys/jdx-secretive.pub", "keys/bamboo-tpm.pub"]

[bootstrap.ssh.config."*"]
os = ["macos"]
identity_agent = "secretive"
```

### `bootstrap.ssh.authorized_keys`

```toml
[bootstrap.ssh.authorized_keys.deploy]
keys = ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIdM/MDuMaebX95SANsoQ+GnX3Ogc4IDx6RAYmLvp933 ci@example"]
```

### `bootstrap.ssh.authorized_keys.<key>`

```toml
[bootstrap.ssh.authorized_keys.jdx]
mode = "exact"                   # or "ensure", the default
key_files = ["keys/bamboo-tpm.pub"]
```

### `bootstrap.ssh.authorized_keys.<key>.keys`

```toml
[bootstrap.ssh.authorized_keys.deploy]
keys = [
  'from="10.0.0.0/8" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIdM/MDuMaebX95SANsoQ+GnX3Ogc4IDx6RAYmLvp933 ci@example',
]
```

### `bootstrap.ssh.authorized_keys.<key>.key_files`

```toml
[bootstrap.ssh.authorized_keys.jdx]
key_files = ["keys/jdx-secretive.pub", "~/.ssh/extra.pub"]
```

### `bootstrap.ssh.authorized_keys.<key>.mode`

```toml
[bootstrap.ssh.authorized_keys.jdx]
mode = "exact" # remove every key not declared, after a backup
key_files = ["keys/jdx-secretive.pub"]
```

### `bootstrap.ssh.authorized_keys.<key>.os`

```toml
[bootstrap.ssh.authorized_keys.jdx]
os = ["macos"]
key_files = ["keys/bamboo-tpm.pub"]
```

### `bootstrap.ssh.hardware_keys`

```toml
[bootstrap.ssh.hardware_keys.deploy] # ~deploy/.ssh/id_hardware.pub
```

### `bootstrap.ssh.hardware_keys.<key>`

```toml
[bootstrap.ssh.hardware_keys.deploy]
name = "id_ecdsa_tpm" # ~deploy/.ssh/id_ecdsa_tpm.pub
```

### `bootstrap.ssh.hardware_keys.<key>.name`

```toml
[bootstrap.ssh.hardware_keys.deploy]
name = "id_ecdsa_tpm"
```

### `bootstrap.ssh.hardware_keys.<key>.os`

```toml
[bootstrap.ssh.hardware_keys.deploy]
os = ["linux"]
```

### `bootstrap.ssh.config`

```toml
[bootstrap.ssh.config."mac-ci-*"]
user = "jdx"
identity_agent = "~/.ssh/tpm-agent.sock"
identity_file = "~/.ssh/id_ecdsa_tpm.pub"
identities_only = true
```

### `bootstrap.ssh.config.<key>`

```toml
[bootstrap.ssh.config.bastion]
hostname = "203.0.113.10"
port = 2222
identity_agent = "1password"
```

### `bootstrap.ssh.config.<key>.hostname`

```toml
[bootstrap.ssh.config.bastion]
hostname = "203.0.113.10"
```

### `bootstrap.ssh.config.<key>.user`

```toml
[bootstrap.ssh.config."mac-ci-*"]
user = "jdx"
```

### `bootstrap.ssh.config.<key>.identity_agent`

```toml
[bootstrap.ssh.config."*"]
os = ["macos"]
identity_agent = "secretive" # or "1password", "none", or a socket path
```

### `bootstrap.ssh.config.<key>.identity_file`

```toml
[bootstrap.ssh.config."mac-ci-*"]
identity_agent = "~/.ssh/tpm-agent.sock"
identity_file = "~/.ssh/id_ecdsa_tpm.pub"
```

### `bootstrap.ssh.config.<key>.security_key_provider`

```toml
[bootstrap.ssh.config."*"]
os = ["macos"]
identity_file = "~/.ssh/id_hardware"
security_key_provider = "/usr/lib/ssh-keychain.dylib"
```

### `bootstrap.ssh.config.<key>.os`

```toml
[bootstrap.ssh.config."*"]
os = ["macos"]
identity_agent = "secretive"
```

### `bootstrap.tools`

```toml
[bootstrap.tools.mise-ci]
tools = { rust = "1.91.1" }
env = { CARGO_HOME = "/opt/mise-ci/cargo", RUSTUP_HOME = "/opt/mise-ci/rustup" }
```

### `bootstrap.tools.<account>`

```toml
[bootstrap.tools.mise-ci]
tools = { node = ["22", "24"] }
env = { MISE_DATA_DIR = "/opt/mise-ci/mise" }
```

### `bootstrap.tools.<account>.tools`

```toml
[bootstrap.tools.mise-ci]
tools = { rust = "1.91.1", "rust[profile=minimal]" = "stable" }
```

### `bootstrap.tools.<account>.tools.<tool>`

```toml
[bootstrap.tools.mise-ci.tools]
node = ["22", "24"]
```

### `bootstrap.tools.<account>.env`

```toml
[bootstrap.tools.mise-ci]
tools = { rust = "1.91.1" }
env = { CARGO_HOME = "/opt/mise-ci/cargo", RUSTUP_HOME = "/opt/mise-ci/rustup" }
```

### `bootstrap.tools.<account>.env.<NAME>`

```toml
[bootstrap.tools.mise-ci.env]
CARGO_HOME = "/opt/mise-ci/cargo"
```

### `bootstrap.tools.<account>.mise`

```toml
[bootstrap.tools.mise-ci]
tools = { "rust[components=rustfmt,clippy]" = "stable" }
mise = "/usr/local/libexec/mise"
```

### `bootstrap.settings`

```toml
[bootstrap.settings.macos.dock]
autohide = true

[bootstrap.settings.omarchy.appearance]
blur = true
```

### `bootstrap.settings.macos`

```toml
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
```

### `bootstrap.settings.macos.dock`

```toml
[bootstrap.settings.macos.dock]
apps = ["/Applications/Safari.app", "~/Applications/Zed.app"]
autohide = true
orientation = "left"
tilesize = 48
show_recents = false
```

### `bootstrap.settings.macos.finder`

```toml
[bootstrap.settings.macos.finder]
show_all_files = true
show_pathbar = true
show_status_bar = true
preferred_view_style = "column"
```

### `bootstrap.settings.macos.keyboard`

```toml
[bootstrap.settings.macos.keyboard]
key_repeat = 2
initial_key_repeat = 15
press_and_hold = false
automatic_capitalization = false
```

### `bootstrap.settings.macos.trackpad`

```toml
[bootstrap.settings.macos.trackpad]
tap_to_click = true
three_finger_drag = true
```

### `bootstrap.settings.macos.defaults`

```toml
[bootstrap.settings.macos.defaults."com.apple.screencapture"]
location = "~/Screenshots"
type = "png"

[bootstrap.settings.macos.defaults.NSGlobalDomain]
AppleShowAllExtensions = true
NSAutomaticQuoteSubstitutionEnabled = false
```

### `bootstrap.settings.macos.defaults.<key>`

```toml
[bootstrap.settings.macos.defaults."com.apple.screencapture"]
location = "~/Screenshots"
type = "png"
disable-shadow = true
```

### `bootstrap.settings.macos.defaults.<key>.<key>.<key>`

```toml
[bootstrap.settings.macos.defaults."com.apple.finder".FXInfoPanesExpanded]
General = true
Preview = false
```

### `bootstrap.settings.macos.defaults.<key>.<key>.<key>.<key>`

```toml
[bootstrap.settings.macos.defaults."com.apple.symbolichotkeys".AppleSymbolicHotKeys."64"]
enabled = false
```

### `bootstrap.settings.macos.defaults.<key>.<key>.<key>.<key>.<key>`

```toml
[bootstrap.settings.macos.defaults."com.apple.symbolichotkeys".AppleSymbolicHotKeys."64".value]
parameters = [32, 49, 1048576]
type = "standard"
```

### `bootstrap.settings.macos.defaults_entries`

```toml
[[bootstrap.settings.macos.defaults_entries]]
domain = "com.apple.finder"
key = "FXPreferredViewStyle"
value = "clmv"

[[bootstrap.settings.macos.defaults_entries]]
domain = "com.apple.dock"
key = "persistent-apps"
host = "current"
value = []
```

### `bootstrap.settings.macos.login_items`

```toml
[bootstrap.settings.macos.login_items]
apps = ["/Applications/Rectangle.app", "~/Applications/Raycast.app"]
exclusive = false
```

### `bootstrap.settings.host`

```toml
[bootstrap.settings.host]
hostname = "{{ bootstrap.host.name }}"
timezone = "Etc/UTC"
```

### `bootstrap.settings.host.hostname`

```toml
[bootstrap.settings.host]
hostname = "web-1"
```

### `bootstrap.settings.host.timezone`

```toml
[bootstrap.settings.host]
timezone = "America/Chicago"
```

### `bootstrap.settings.git`

```toml
[bootstrap.settings.git]
init.defaultBranch = "main"
pull.rebase = true
safe.directory = ["/srv/app", "/srv/web"]

[bootstrap.settings.git.user]
email = "me@example.com"
```

### `bootstrap.settings.git.<key>`

```toml
[bootstrap.settings.git]
init.defaultBranch = "main"   # a string, a boolean or an integer
safe.directory = ["/srv/app"] # every value of a key Git allows more than once
```

### `bootstrap.settings.git.<key>.<key>`

```toml
[bootstrap.settings.git.user]
email = "me@example.com"

[bootstrap.settings.git.url."git@github.com:"]
insteadOf = "https://github.com/"
```

### `bootstrap.settings.git.<key>.<key>.<key>`

```toml
[bootstrap.settings.git.url."git@github.com:"]
insteadOf = "https://github.com/"
```
