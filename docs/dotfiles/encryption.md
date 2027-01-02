---
description: "Encrypt tracked dotfiles before mise saves them to Git, choose age or SSH recipients, and remove plaintext from shared history."
socialDescription: "Encrypt tracked dotfiles before saving them to Git, and remove plaintext from history."
---

# Encrypted files

mise can encrypt a tracked file with age before it saves the file to Git, so
the history and your origin hold only ciphertext while the file you edit stays
readable. Set it up before a file's first save: encrypting a file later does
not remove the plaintext versions already in history.

## Encrypt a file {#encrypt-a-file}

List public recipients in your global config and mark the file or directory
for encryption:

```toml
[history.encryption]
recipients = ["<age-or-plugin-public-recipient>", "<recovery-public-recipient>"]

[dotfiles]
"~/.config/app/credentials" = { mode = "track", encrypt = true }
```

Replace the placeholders with public recipients for your machines and an
independent recovery key; [Choose recipients](#choose-recipients) shows how to
get them. Public recipients travel with the repository. Keep the private keys
outside tracking.

To track a new file encrypted from its first checkpoint, configure the
recipients first and then run:

```sh
mise dot track ~/.config/app/credentials --encrypt
```

Run `mise dot track --encrypt` on its own, not as the command inside
[`mise dot capture`](/dotfiles/history.html#capturing-an-external-command), so
that mise can check the first encrypted checkpoint before it saves the entry.

Tracked template sources can be encrypted too:

```toml
[dotfiles]
"~/templates/private" = { mode = "track", encrypt = true }
"~/.config/app/config" = { mode = "template", source = "~/templates/private/app.tera" }
```

The rendered output is not encrypted. Set its
[permissions](/dotfiles/lifecycle.html#permissions), and track it, separately.

## What encryption covers {#what-encryption-covers}

mise encrypts file contents before it stores them in Git. File names and
public metadata stay visible, and the files you edit or restore stay
unencrypted. Missing recipients stop encryption; missing identities stop
decryption. mise never falls back to saving plaintext. If an entry sets both
`encrypt = true` and `allow_plaintext = true`, its files are encrypted.

mise encrypts each saved version to every recipient in the list. A machine
without a matching identity can save new encrypted versions locally, but
cannot read the saved versions. Both sync and pull can fail with
`cannot unlock <path>` instead of skipping a file they need to read.

## Choose recipients {#choose-recipients}

A recipient is a public key. Every machine that must read the history needs
its own recipient in the list. mise accepts these forms:

| Recipient        | Example                        | Notes                                                       |
| ---------------- | ------------------------------ | ----------------------------------------------------------- |
| age post-quantum | `age1pq1...`                   | From `age-keygen` (age 1.4 and later). Works unattended.    |
| age x25519       | `age1qyqszq...`                | From `age-keygen -pq=false`. Works unattended.              |
| SSH public key   | `ssh-ed25519 AAAAC3Nza...`     | Your existing key, if it has no passphrase.                 |
| Tagged age       | `age1tag1...`, `age1tagpq1...` | Can encrypt unattended; decryption depends on the identity. |
| age plugin       | `age1yubikey1...`              | Interactive only; see the warning below.                    |

age does not put a post-quantum recipient in the same file as a classic one
(x25519, SSH, `age1tag1...`, or a plugin): a list that mixes them fails to
encrypt. Use one kind for every recipient of a file.

The matching private key is the identity mise decrypts with. mise finds
identities at `~/.config/mise/age.txt`, `~/.ssh/id_ed25519`, and
`~/.ssh/id_rsa`. Point it elsewhere with the
[`age.key_file`](/configuration/settings.html#age.key_file),
[`age.identity_files`](/configuration/settings.html#age.identity_files), or
[`age.ssh_identity_files`](/configuration/settings.html#age.ssh_identity_files)
settings.

::: warning Plugin recipients stop automatic saves
Plugin recipients such as `age1yubikey1...` need an interactive terminal, and
mise parses the whole list at once. The watcher runs in the background, so a
list that contains any plugin recipient stops automatic saving with
`plugin-dependent age recipients require interactive synchronization`, even
when native recipients are in the list too. For files the watcher saves, use
only the age, tagged, and SSH forms.
:::

### Save and sync without a terminal {#save-and-sync-without-a-terminal}

Tagged recipients such as `age1tagpq1...` are public keys. The watcher and
`mise dot save` can encrypt to them without the hardware or its private
identity. Publishing those saves with `mise dot sync` is different: sync
reads encrypted versions to reconcile with the origin, even when there are
no edits from another machine. `mise dot sync --fetch-only` also reconciles.

mise does not start hardware identity plugins without an interactive
terminal, even if the device is set up not to ask for a PIN or touch.
If all your recipients rely on hardware identities, local saves can
continue in the background, but run sync and pull from a terminal with a
matching identity and its age plugin installed. For unattended sync, include
a compatible software recipient and make its matching identity available to
the service. Add that recipient before saving. For an existing hardware-only
setup, [re-encrypt the saved versions](#change-recipients) and sync from a
terminal to publish the new versions before relying on background sync.

### Use an existing SSH key {#use-an-existing-ssh-key}

If your SSH private key has no passphrase, its public key works as a recipient
without new tools. Add the contents of the `.pub` file:

```sh
cat ~/.ssh/id_ed25519.pub
```

```toml
[history.encryption]
recipients = ["ssh-ed25519 AAAAC3Nza... you@desktop"]
```

mise then decrypts with `~/.ssh/id_ed25519`.

mise does not prompt for SSH key passphrases, so a passphrase-protected key
cannot decrypt history at all. The error names the file and the reason when
mise first needs it. Generate a dedicated age key instead. This differs from
Git authentication, where a passphrase-protected key in an SSH agent is the
better choice: an agent does not help age decryption.

### Generate a dedicated age key {#generate-a-dedicated-age-key}

Install the age CLI and create an identity:

```sh
mise use -g age
mkdir -p ~/.config/mise
mise exec -- age-keygen -o ~/.config/mise/age.txt
# Public key: age1qyqszq...
```

`age.txt` holds the private identity, and mise reads it from that path. The
printed `age1...` value is the recipient. Keep the file out of tracking, and
restrict it with `chmod 600 ~/.config/mise/age.txt`. Repeat this on each
machine and add every public key to `recipients`.

### Add a recovery recipient {#add-a-recovery-recipient}

If you lose the only machine that holds an identity, the encrypted history
becomes unreadable, because re-encrypting requires decrypting first. Generate
a second identity that lives on none of your machines:

```sh
(umask 077 && mise exec -- age-keygen -o ~/recovery-key.txt)
cat ~/recovery-key.txt
```

Add its public key to `recipients`, store the file's contents in a password
manager or another offline place, then delete the local copy:

```sh
rm ~/recovery-key.txt
```

Treat it like a backup code: it decrypts everything encrypted after you add
it. Do not leave it in a tracked path, or anywhere the watcher saves.

A configuration for two machines plus recovery:

```toml
[history.encryption]
recipients = [
  "age1qyqszq...",  # desktop
  "age1ljx8w2...",  # laptop
  "age1v9zm4f...",  # recovery, stored in the password manager
]
```

A replacement machine needs both Git access to the origin and a matching age
identity. Keep the two recoverable separately, and test restoring onto a fresh
machine before you rely on it.

### Change recipients {#change-recipients}

After you change the list, a save re-encrypts the files it captures. The
files a save does not capture keep their old encryption: files with
`autosave = false` that the save does not name, and
[variants](/dotfiles/history.html#variants) for other platforms. To
re-encrypt those too, run this after changing the list:

```sh
mise dot save --re-encrypt
```

It re-encrypts the saved version of each file and does not save unsaved
edits. This machine must be able to unlock every file. If it cannot unlock
some, nothing is saved, and the error lists each one.

Commits already in history keep the recipients they were written with, so a
machine added later can read the versions saved after the change, not the
ones before it. Add every machine's recipient before you save private
contents that all of them must read.

When you replace a key, for example to move to a post-quantum one, keep the old
identity for as long as you want to read those versions: an age key stays in
`age.txt`, and an SSH key stays where mise
[reads it](#use-an-existing-ssh-key). Without it,
you cannot roll back to them or diff them. That includes
`mise dot history diff latest` right after `--re-encrypt`, which compares the
new checkpoint with the one before it.

## Plaintext already in history {#plaintext-already-in-history}

Encrypting a file that was saved before leaves its earlier plaintext versions
in Git. Before a push, mise checks every reachable commit, including
intermediate saves and merge parents, against your encryption settings. An
earlier plaintext version blocks the push even if the newest version is
encrypted. To push, remove that history or explicitly allow it.

### Secrets in saved versions {#secrets-in-saved-versions}

The credential filter looks at file names, so a tracked `~/.bashrc` is saved
however many tokens you export in it. Before a push, mise also reads the
versions the origin does not have yet and refuses to publish when a line looks
like a secret: a provider token (`ghp_`, `github_pat_`, `glpat-`, `sk-`,
`AKIA`, `xox`), a private key block, or an assignment to a name ending in
`_KEY`, `_TOKEN`, `_SECRET`, or `_PASSWORD`. The error names the file, line,
column, saved version, and matched rule or key name, never the value.
`mise dot status` and `mise doctor` show it until a sync can publish again; in
the meantime mise still saves checkpoints and fetches. Files
over 1 MiB and binary files are not read, and very long lines in minified
`.js`, `.mjs`, `.cjs`, `.css`, and `.map` files are checked only for provider
tokens and private key blocks.

Removing the secret from the file does not help, because the earlier version
still holds it, and encrypting the file only protects later saves. Rotate the
secret, [remove the plaintext from history](#remove-plaintext-from-history),
and encrypt the file before you save it again. To publish anyway, use
[`--allow-plaintext-history`](#allow-plaintext-history), which skips this check
along with the encryption check. Versions the origin already has are not read
again.

When the scan flags a harmless value, such as a placeholder in an app's config,
list it in
[`history.allow_secret_values`](/configuration/settings.html#history.allow_secret_values)
in your global config instead of skipping the check:

```toml [~/.config/mise/config.toml]
[settings.history]
allow_secret_values = ["ctx7_api_key"]
```

The error says which columns of the line hold the value to list. In YAML or
prose, that is everything after the colon, up to the end of the line or a
comment. The scan then ignores that value where it is a whole value, not a key
name or part of a longer value. In a code span of a Markdown file (`.md`,
`.markdown`) that is on one line, with nothing but `,.;:!?)]|*` between it and
the next space, the value ends at the closing backtick, so list `host+tpm2` for a note that says `--with-key=host+tpm2`. A line that also holds another suspicious value is
still refused, and the encryption check still runs.

When a vendored or generated file triggers false positives, exempt its path
with
[`history.allow_secret_paths`](/configuration/settings.html#history.allow_secret_paths)
in your global config:

```toml [~/.config/mise/config.toml]
[settings.history]
allow_secret_paths = ["~/.config/doom/debug-adapters/js-debug/**"]
```

Patterns may start with `~/` (matching under `home/` and any `home@<variant>/`)
or match the saved history path shown in the error (`home/...` or `config/...`).
Both settings are ignored in project config, and neither skips the encryption
check for files marked `encrypt = true`. The scan is a safety net for obvious
cases, not proof that a version is free of secrets.

### Allow plaintext history {#allow-plaintext-history}

To publish the older unencrypted versions anyway, skip the check for one sync:

```sh
mise dot sync --allow-plaintext-history
```

To allow it for every sync and pull, including the watcher's, add this to your
global config:

```toml
[settings.history]
allow_plaintext_history = true
```

Both publish the old plaintext to the origin. New saves still follow each
file's encryption setting. mise ignores
[`history.allow_plaintext_history`](/configuration/settings.html#history.allow_plaintext_history)
in project config.

### Remove plaintext from history {#remove-plaintext-from-history}

If you saved credentials before you turned on encryption, rotate them first.
Encryption does not protect the copies in older commits, even in a private
repository.

Stop the watcher service and back up the history repository. Keep the backup
secure, because it contains the plaintext too. If the service has the
`mise-history` name used on these pages, stop it and remove its installed
definition:

```sh
mise bootstrap services remove mise-history
```

This uses the user service manager on Linux, macOS, and Windows, and keeps it
from restarting the watcher during the repair. If you named the service
differently, use that name.

If the plaintext was never pushed, run
[`mise dot history purge`](/dotfiles/history.html#purge) on the file. It removes
only that file's versions and keeps every other checkpoint. The rest of this
section is the manual alternative, and the way to clean up history the origin
already has.

You can also drop the affected checkpoints and
save the current file again with encryption on. This drops all checkpoints
after the last safe commit, including changes to other files. Find that commit
with `mise dot history`, or inspect the repository with the `git log` command
below.

Replace `safe` and the credentials path below with your commit and tracked
file, and make sure encryption is configured for that path before you save.
History uses a bare Git repository, so move the branch with `git update-ref`:

```sh
repo="${MISE_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/mise}/history/repo.git"
git --git-dir="$repo" log --all -- home/.config/app/credentials
old="$(git --git-dir="$repo" rev-parse refs/heads/main)"
safe="<commit before plaintext was saved>"

if git --git-dir="$repo" merge-base --is-ancestor "$safe" "$old"; then
  git --git-dir="$repo" update-ref -m "remove plaintext history" \
    refs/heads/main "$safe" "$old" &&
    mise dot save ~/.config/app/credentials \
      --description "save encrypted credentials" &&
    mise dot sync
fi
```

The ancestry check rejects commits outside the current history. Passing `old`
to `update-ref` makes it fail if another process has moved the branch. The
save records the live file with encryption and rebuilds mise's checkpoint
index. Moving the branch makes the discarded commits unreachable but does not
erase their plaintext objects from the repository right away. Once you have
checked the repaired history and no longer need those objects for recovery,
remove them:

```sh
git --git-dir="$repo" reflog expire --expire=now --all
git --git-dir="$repo" gc --prune=now
```

The backup still contains the discarded history. Delete it only when you no
longer need it.

To keep later checkpoints instead, use a tool such as
[git-filter-repo](https://github.com/newren/git-filter-repo) on a separate,
secure copy. Check that no reachable commit contains plaintext for the
protected path before you replace the local `refs/heads/main`. Do not filter
mise's active repository in place.

If the plaintext was already pushed, pause history on every machine that uses
the repository. Repair the history, then push the replacement branch with
Git's `--force-with-lease`; mise itself never force-pushes. On every other
machine, move the existing history store to a secure backup and run
`mise bootstrap --adopt <url>` to start a fresh store from the reviewed
replacement. A fresh adoption compares existing files with the incoming setup
before it creates local ancestry: identical files are accepted, and files that
differ wait for your decision. A machine that still has unrelated local
history you want to discard can
[replace it in one operation](/dotfiles/sync.html#adopt-the-origins-history)
with `mise bootstrap --adopt <url> --replace-history --yes`.

An ordinary `mise dot sync` never replaces existing history. Do not restart
any watcher until every machine uses the replacement, or an old store can
bring the plaintext back. Your Git host may still keep old objects or backups.

Once the repair is complete, restart the watcher:

```sh
mise bootstrap services apply
```
