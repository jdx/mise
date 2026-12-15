---
description: "Set macOS user preferences, such as Dock, Finder, keyboard, and trackpad settings, from mise.toml as the defaults command would."
socialDescription: "Set macOS user preferences from mise.toml as the defaults command would."
---

# macOS defaults

Declare macOS preferences in `mise.toml`, and
[`mise bootstrap`](/bootstrap.html), or
[`mise bootstrap macos defaults apply`](/cli/bootstrap/macos/defaults/apply.html),
writes them the way the `defaults` command does. Common Dock, Finder, keyboard,
and trackpad settings have named keys; anything else goes in
`[bootstrap.settings.macos.defaults]` by domain and key.

::: warning Moved from `[bootstrap.macos]`
These keys used to live under `[bootstrap.macos]`: `[bootstrap.macos.dock]`,
`finder`, `keyboard`, `trackpad`, `defaults`, `defaults_entries`, and
`login_items`. That spelling still works and is deprecated. mise starts warning
about it in 2027.5.0 and stops reading it in 2028.5.0. Move each table under
`[bootstrap.settings.macos]`, keeping its keys as they are. When a key is set in
both places, the new spelling wins.

mise versions older than this one ignore `[bootstrap.settings.macos]`, so keep
the old spelling until every machine that reads the config has updated.
[`[bootstrap.macos.launchd.agents]`](/bootstrap/launchd.html) stays where it is.
:::

## Example

```toml
[bootstrap.settings.macos.dock]
autohide = true
orientation = "left"
tilesize = 48
show_recents = false

[bootstrap.settings.macos.finder]
show_all_files = true
show_pathbar = true
preferred_view_style = "list"

[bootstrap.settings.macos.keyboard]
key_repeat = 2
initial_key_repeat = 15
press_and_hold = false

[bootstrap.settings.macos.trackpad]
tap_to_click = true

[bootstrap.settings.macos.defaults]
"com.apple.screencapture" = { type = "png", "disable-shadow" = true }
```

Apply as the user whose preferences should change:

```sh
mise bootstrap macos defaults apply --dry-run
mise bootstrap macos defaults apply
```

mise writes each preference that is missing or different and leaves the rest
alone. Dock, Finder, and the menu bar read many preferences only when they
start, so [restart them](#app-restarts) to see the change.

## Named settings {#friendly-sections}

Each named key writes one preference, or two for the trackpad keys. An unknown
key, a value of the wrong type, or a value outside the listed choices is
ignored with a warning.

`[bootstrap.settings.macos.dock]` writes to the `com.apple.dock` domain:

| Key                      | Preference key           | Value                                                                      |
| ------------------------ | ------------------------ | -------------------------------------------------------------------------- |
| `autohide`               | `autohide`               | Boolean: hide the Dock until the pointer reaches it                        |
| `autohide_delay`         | `autohide-delay`         | Number of seconds before a hidden Dock appears, such as `0`                |
| `autohide_time_modifier` | `autohide-time-modifier` | Number of seconds the show and hide animation takes, such as `0.5`         |
| `orientation`            | `orientation`            | `"bottom"`, `"left"`, or `"right"`                                         |
| `tilesize`               | `tilesize`               | Integer icon size                                                          |
| `magnification`          | `magnification`          | Boolean: enlarge icons under the pointer                                   |
| `largesize`              | `largesize`              | Integer size of enlarged icons                                             |
| `show_recents`           | `show-recents`           | Boolean: show recent apps in the Dock                                      |
| `mru_spaces`             | `mru-spaces`             | Boolean: rearrange Spaces by most recent use                               |
| `apps`                   | `persistent-apps`        | List of application paths; see [Pin Dock applications](#dock-applications) |

`[bootstrap.settings.macos.finder]` writes to `com.apple.finder`, except one key:

| Key                           | Domain             | Preference key                      | Value                                                          |
| ----------------------------- | ------------------ | ----------------------------------- | -------------------------------------------------------------- |
| `show_all_files`              | `com.apple.finder` | `AppleShowAllFiles`                 | Boolean: show hidden files                                     |
| `show_pathbar`                | `com.apple.finder` | `ShowPathbar`                       | Boolean: show the path bar                                     |
| `show_status_bar`             | `com.apple.finder` | `ShowStatusBar`                     | Boolean: show the status bar                                   |
| `show_extensions_warning`     | `com.apple.finder` | `FXEnableExtensionChangeWarning`    | Boolean: warn before changing a file extension                 |
| `sort_folders_first`          | `com.apple.finder` | `_FXSortFoldersFirst`               | Boolean: keep folders on top when sorting by name              |
| `preferred_view_style`        | `com.apple.finder` | `FXPreferredViewStyle`              | `"icon"`, `"list"`, `"column"`, or `"gallery"`                 |
| `save_new_documents_to_cloud` | `NSGlobalDomain`   | `NSDocumentSaveNewDocumentsToCloud` | Boolean: save new documents to iCloud by default, in every app |

`[bootstrap.settings.macos.keyboard]` writes to `NSGlobalDomain`:

| Key                             | Preference key                         | Value                                                           |
| ------------------------------- | -------------------------------------- | --------------------------------------------------------------- |
| `key_repeat`                    | `KeyRepeat`                            | Integer: interval between repeated keys; lower is faster        |
| `initial_key_repeat`            | `InitialKeyRepeat`                     | Integer: delay before a held key repeats; lower is shorter      |
| `press_and_hold`                | `ApplePressAndHoldEnabled`             | Boolean: `false` repeats a held key instead of offering accents |
| `automatic_capitalization`      | `NSAutomaticCapitalizationEnabled`     | Boolean                                                         |
| `automatic_spelling_correction` | `NSAutomaticSpellingCorrectionEnabled` | Boolean                                                         |
| `fn_state`                      | `com.apple.keyboard.fnState`           | Boolean: `true` makes F1 to F12 act as standard function keys   |

`[bootstrap.settings.macos.trackpad]` writes each key to both
`com.apple.AppleMultitouchTrackpad` and
`com.apple.driver.AppleBluetoothMultitouch.trackpad`, for built-in and
Bluetooth trackpads:

| Key                 | Preference key            | Value                            |
| ------------------- | ------------------------- | -------------------------------- |
| `tap_to_click`      | `Clicking`                | Boolean: tap to click            |
| `three_finger_drag` | `TrackpadThreeFingerDrag` | Boolean: drag with three fingers |

## Pin Dock applications {#dock-applications}

`apps` declares the applications pinned in the Dock, in order:

```toml
[bootstrap.settings.macos.dock]
apps = [
  "/System/Applications/Utilities/Terminal.app",
  "/Applications/Firefox.app",
  "~/Applications/Example.app",
]
```

Paths must be absolute or start with `~/`, end in `.app`, and contain no `..`.
Duplicates, including symlinks to the same application, are rejected. Every
application must exist before mise applies a changed layout. Leave out `apps` to
leave the layout alone; `apps = []` removes every application tile mise
recognizes.

mise adds, removes, and reorders the applications in `com.apple.dock`'s
`persistent-apps` preference, and keeps each existing tile's bookmark and
metadata. It resolves symlinks to match applications, and new tiles keep the
path you declared. Other kinds of tiles and tiles mise does not recognize stay
as they are, and `persistent-others`, which holds the Dock's folders and
files, is not touched. Running apps that are not pinned, and the recent apps
section, are outside this list.

Status compares paths and order, so metadata that Dock adds does not count as
a change. Moving a pinned app by hand does, and the next apply restores the
declared order. mise has no command to capture your current Dock into the
config.

## Open apps at login {#login-items}

`[bootstrap.settings.macos.login_items]` declares the applications that open when you
log in, the list under System Settings → General → Login Items & Extensions →
Open at Login:

```toml
[bootstrap.settings.macos.login_items]
apps = [
  "/Applications/Bitwarden.app",
  "/Applications/Ghostty.app",
  "~/Applications/Example.app",
]
```

Paths follow the same rules as [`dock.apps`](#dock-applications): absolute or
starting with `~/`, ending in `.app`, no `..`, and no duplicates.

By default the list is additive. `mise bootstrap status` reports declared apps that
are missing and `apply` adds them, but entries you did not declare are left
alone, because apps such as Rectangle register themselves. Set
`exclusive = true` to make the config own the whole list, so `apply` also
removes undeclared entries:

```toml
[bootstrap.settings.macos.login_items]
apps = ["/Applications/Ghostty.app"]
exclusive = true
```

Across config files, `apps` are combined and the most local `exclusive` wins.
With several selected config roots, `exclusive` applies only if every root that
sets it says `true`.

mise manages the list with the `LSSharedFileList` API, because `SMAppService`
can only register the calling app. Apple has deprecated that API since macOS
10.11 but it still works. If mise cannot open the list, it reports an error
instead of changing anything. `mise bootstrap macos defaults apply` applies
login items together with defaults.

On a Mac enrolled in MDM, a Managed Login Items profile can take over an app
that mise added. macOS then keeps the app in a managed list that the
`LSSharedFileList` API does not show. The app still opens at login, but
`mise bootstrap status` reports it as missing. `apply` tries to add it again,
macOS declines because the record exists, and mise warns that the app was not
added instead of reporting the add.

## Turn off Spotlight indexing {#spotlight}

Spotlight indexes every file it sees, so on a CI runner or a build machine
`mds_stores` spends CPU time indexing build output that nobody searches.
`[bootstrap.settings.macos.spotlight]` turns indexing off, or back on, for the
whole machine:

```toml
[bootstrap.settings.macos.spotlight]
indexing = false
```

mise reads `mdutil -as` and runs `sudo mdutil -a -i off` (or `on`) only when a
volume has the other state; otherwise apply reports that indexing is already
off. Volumes that Spotlight cannot index, such as the ones `mdutil -as` reports
as "Indexing and searching disabled", are not compared. A volume whose state
`mdutil` cannot report, such as "Error: unknown indexing state.", is not
compared either: status lists it as unknown and apply warns about it. Indexing is a
machine-wide setting, so it needs `sudo`: mise runs it through the same
privileged helper it uses for [system files](/bootstrap/files.html).

```sh
mise bootstrap macos defaults apply --dry-run
# sudo mdutil -a -i off
```

`mdutil -a` changes the volumes that are mounted when it runs. A volume you
mount later keeps its own setting, and `mise bootstrap status` reports it as
drift until the next apply. Status shows the setting as `spotlight indexing`,
with the volumes that differ, and `mise bootstrap plan` lists it as
`spotlight:indexing`. The most local config that sets `indexing` wins. When
`[bootstrap] config_roots` selects several roots, they must agree on it; if they
do not, the `macos-defaults` step on macOS fails without running `mdutil`.

## Raw defaults

Each key under `[bootstrap.settings.macos.defaults]` is a preferences domain, and each
key inside it a preference. Quote a domain that contains dots. TOML values map
to property list types:

| TOML value | Property list type | Example                        |
| ---------- | ------------------ | ------------------------------ |
| boolean    | boolean            | `autohide = true`              |
| integer    | integer            | `tilesize = 48`                |
| float      | real               | `scale = 1.5`                  |
| string     | string             | `orientation = "left"`         |
| array      | array              | `favorite-spaces = [1, 2, 3]`  |
| table      | dictionary         | `options = { enabled = true }` |

Arrays and tables are converted recursively, so nested values keep their types.
For example, a Dock entry can be an array of dictionaries:

```toml
[bootstrap.settings.macos.defaults."com.apple.dock"]
"persistent-apps" = [
  { "tile-type" = "file-tile", "tile-data" = { "file-label" = "Terminal" } },
]
```

A declared value replaces the whole preference; mise does not merge arrays or
dictionaries element by element. To change one value inside a dictionary, see
[Change one value in a dictionary](#targeted-dictionary-updates). TOML dates
and times are skipped with a warning, and binary data has no TOML type, so
neither is supported.

### Templates in values {#templates}

String values under `[bootstrap.settings.macos.defaults]` and in
`[[bootstrap.settings.macos.defaults_entries]]` are
[templates](/templates.html), including strings nested in arrays and tables, so
one config can serve several users and machines:

```toml
[bootstrap.settings.macos.defaults."com.apple.screencapture"]
location = "{{ env.HOME }}/Pictures/Screenshots"
```

Keys are not rendered, and `exec()` is not available. A value that fails to
render warns and is skipped. macOS geometry strings such as
<code v-pre>{{0, 0}, {800, 600}}</code> are kept as written. Wrap any other literal
<code v-pre>{{</code>, <code v-pre>{%</code>, or <code v-pre>{#</code> in
<code v-pre>{% raw %}…{% endraw %}</code>. Named settings such as
`[bootstrap.settings.macos.dock]` are not templates.

### Find a preference's domain and key {#finding-keys}

Change the setting in System Settings and compare the output of
`defaults read` before and after, or read a domain directly:

```sh
defaults read com.apple.dock
defaults read-type com.apple.dock tilesize
```

## Explicit entries

Use `[[bootstrap.settings.macos.defaults_entries]]` when a preference needs a host scope
or a path inside a dictionary. Each entry takes:

| Field    | Value                                                                                                              |
| -------- | ------------------------------------------------------------------------------------------------------------------ |
| `domain` | Preferences domain, such as `"NSGlobalDomain"`; `-g` and `-globalDomain` mean the same                             |
| `key`    | Preference key                                                                                                     |
| `value`  | Any type in the table above                                                                                        |
| `host`   | `"any"` (the default) or `"current"`                                                                               |
| `scope`  | `"user"` (the default) or `"system"`; see [System-wide preferences](/bootstrap/macos-host.html#system-preferences) |
| `path`   | List of dictionary keys inside the preference                                                                      |

### Current-host preferences

Preferences you would write with `defaults -currentHost` need
`host = "current"`:

```toml
[[bootstrap.settings.macos.defaults_entries]]
domain = "NSGlobalDomain"
key = "com.apple.mouse.tapBehavior"
host = "current"
value = 1
```

mise then reads, writes, and synchronizes the preference for this machine
only. The same domain and key can be managed separately in each scope. Status
labels these domains with `(current host)`, JSON entries include `host`, and
the dry run of a single boolean, number, or string value shows `-currentHost`.

### Change one value in a dictionary {#targeted-dictionary-updates}

Add `path` to change a value inside a shared dictionary without replacing the
values around it. This turns off one keyboard shortcut and keeps its other
settings and every other shortcut:

```toml
[[bootstrap.settings.macos.defaults_entries]]
domain = "com.apple.symbolichotkeys"
key = "AppleSymbolicHotKeys"
path = ["64", "enabled"]
value = false
```

Each component of `path` is a literal dictionary key, so a dot in a component
is not a separator. A path needs at least one component, and array indexes are
not supported. `value` replaces the selected value in full, even when it is an
array or dictionary.

mise reads the existing preference in the selected host scope, changes the
selected value, and writes the result. Other values keep their types, including
data and dates. Missing dictionaries along the path are created; an existing
value along the path that is not a dictionary is an error. Status compares only
the selected value, and the dry run shows its path. Quit the app first if it
rewrites this preference while it runs.

Two entries for the same preference and host where one path contains the other,
or a path entry and a whole-value declaration for the same preference, are
rejected before anything is written.

## Sandboxed apps

Sandboxed apps such as Safari keep their preferences in
`~/Library/Containers/<domain>/Data/Library/Preferences/<domain>.plist`, not in
`~/Library/Preferences`. When `~/Library/Containers/<domain>` exists, mise
reads and writes the container's file, and current-host entries use the
container's `ByHost` folder. These are the same files `defaults` uses.

An app that has never been launched has no container yet. When a domain is the
bundle identifier of an installed app that has the App Sandbox entitlement but no
container, mise does not write the domain to `~/Library/Preferences`, where the
app would never read it. `status` shows its preferences as unset, and `apply`
asks you to open the app once and run it again. macOS protects other apps'
containers, so your terminal may need Full Disk Access (System Settings >
Privacy & Security) before `apply` can write them.

A container that cannot be written, or an app that has no container yet, does
not stop the run. mise writes the other preferences, continues with the rest of
`apply` or `mise bootstrap`, including the `post-defaults` and `final` hooks,
and then exits with an error that lists the preferences it could not write.
Grant access and restart your terminal, or open the app, then run it again. Any
other failed write stops the run at once.

To create a container during bootstrap instead, open the app in the background
from a `pre-defaults` hook. macOS creates the container shortly after the app
starts, so wait for it:

```toml
[bootstrap.hooks.pre-defaults]
run = '''
open -gj -b com.apple.Safari
for _ in $(seq 20); do
  [ -d ~/Library/Containers/com.apple.Safari ] && break
  sleep 0.5
done
'''
```

## How configs combine {#semantics}

Preferences merge by domain, key, host, and path across the
[config hierarchy](/configuration.html#configuration-hierarchy). A more local
config can change a value that a less local one declared, but it cannot remove
it, and mise never deletes a preference.

Named settings and raw defaults write the same preferences. Within one config
file, a `[bootstrap.settings.macos.defaults]` value wins over a named setting for the
same domain and key, and a `[[bootstrap.settings.macos.defaults_entries]]` entry wins
over both. A raw `persistent-apps` value therefore replaces `apps` in the same
file and is compared as a whole value. Across files, the more local config wins
as usual, so a project's named setting overrides a raw default from your global
config.

A value counts as set only when its type matches too: an integer `1` does not
satisfy `true`, and apply rewrites it as a boolean. Preferences belong to your
user, so mise never uses `sudo` for them, except for
[`scope = "system"` entries](/bootstrap/macos-host.html#system-preferences),
which write the machine-wide preferences in `/Library/Preferences`.

## Restart affected apps {#app-restarts}

Dock, Finder, and the menu bar read many preferences only when they start, so a
stored value can match while the app still shows the old behavior. mise does
not restart them. After it writes to `com.apple.dock`, `com.apple.finder`,
`com.apple.systemuiserver`, `com.apple.menuextra.clock`, or `NSGlobalDomain`, it
prints a reminder naming what to relaunch, and `mise bootstrap` repeats it in
its follow-up summary. Other domains, such as `com.apple.screensaver`, get no
reminder. Relaunch them yourself:

```sh
killall Dock Finder SystemUIServer
```

To restart Dock on every bootstrap, add a [hook](/bootstrap.html#hooks). Hooks
run on every bootstrap that includes the defaults step, even when nothing
changed:

```toml
[bootstrap.hooks]
post-defaults = "killall Dock || true"
```

## Undo a preference

mise never deletes a preference, so removing a declaration leaves the current
value in place. To return a preference to the system default, remove it from
your config and delete it:

```sh
defaults delete com.apple.dock autohide
```

## Preview and apply

```sh
mise bootstrap macos defaults status            # state of each preference
mise bootstrap macos defaults status --json     # the same, as JSON
mise bootstrap macos defaults status --missing  # exit 1 if any preference is unset or differs
mise bootstrap macos defaults apply --dry-run   # print the planned writes
mise bootstrap macos defaults apply             # apply after a confirmation prompt
mise bootstrap macos defaults apply --yes       # apply without prompting
```

Status reports each preference as `set` (it matches), `differs` (a value exists
but does not match, and status shows it), or `unset`. `mise doctor` summarizes
the same drift.

## On Linux and Windows

The sections are ignored on other platforms, so one config can serve several
machines.
[`mise bootstrap macos defaults status`](/cli/bootstrap/macos/defaults/status.html)
and `mise doctor` list the entries as skipped, and `apply` does nothing.

## See also

- [Bootstrap](/bootstrap.html#how-it-runs) for where defaults fall in the run
  order.
- [macOS power and host checks](/bootstrap/macos-host.html) for `pmset`
  settings, machine-wide preferences, and FileVault, automatic login, and
  screen lock checks.
- [macOS LaunchAgents](/bootstrap/launchd.html) for programs that run at login.
- [Homebrew casks](/bootstrap/packages/brew-cask.html) for the applications you
  pin in the Dock.
