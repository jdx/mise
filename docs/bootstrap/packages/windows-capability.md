---
description: "Install and remove optional parts of Windows, such as the OpenSSH server, from mise.toml."
---

# Windows capabilities (windows-capability)

The `windows-capability` manager installs and removes optional parts of Windows
that come from Microsoft, such as the OpenSSH server or a language. Windows
Settings shows them as optional features.

```toml
[bootstrap.packages]
"windows-capability:OpenSSH.Server" = "latest"
"windows-capability:Language.Basic~~~nl-NL~0.0.1.0" = "latest"
"windows-capability:App.StepsRecorder" = { state = "absent" }
```

```sh
mise bootstrap packages apply --manager windows-capability --dry-run
mise bootstrap packages apply --manager windows-capability
```

## Prerequisites

`apply` must run in an elevated (administrator) terminal. mise does not raise a
UAC prompt. `status` works without elevation. On other systems, these entries
show as [`skipped`](/bootstrap/packages/#choose-platforms).

Windows downloads most capabilities from Windows Update, which can take some
minutes. A computer that gets its updates from a company server may not be
allowed to; DISM then fails, and its message and error code are shown.

## Capability names

List the names in an elevated PowerShell:

```powershell
Get-WindowsCapability -Online | Format-Table Name, State
```

Use the full name, such as `Language.Basic~~~nl-NL~0.0.1.0`. When nothing but a
version follows the four `~`, as in `OpenSSH.Server~~~~0.0.1.0`, you can write
only the part before them: `OpenSSH.Server`. A few names, such as
`AzureArcSetup~~~~`, have no version and need the full form. Windows ignores case in names.

The entry's own version must be `"latest"`, since the full name holds the
version. Windows Update keeps installed capabilities up to date, so
`mise bootstrap packages upgrade` does nothing for them.

These are not the features that `Enable-WindowsOptionalFeature` turns on, such
as Hyper-V, which this manager does not handle.

## What mise runs

| Operation             | Command                                                             |
| --------------------- | ------------------------------------------------------------------- |
| Check installed state | None; mise reads it from the registry                               |
| Install               | `dism /Online /Add-Capability /CapabilityName:<name> /NoRestart`    |
| Remove                | `dism /Online /Remove-Capability /CapabilityName:<name> /NoRestart` |

mise never restarts the computer. When a change needs a restart (exit code
3010), mise warns once, in the run that makes the change. From then on it counts
an added capability as installed and a removed one as gone, and a later `status`
or `plan` does not mention the restart that is still needed. You can add a
removed capability again before the restart, but after a second removal Windows
refuses until you restart.

## Start the OpenSSH server

The capability installs the `sshd` service but does not start it. Declare the
service too:

```toml
[bootstrap.packages]
"windows-capability:OpenSSH.Server" = "latest"

[bootstrap.services.sshd]
enabled = true
state = "running"
```

## Remove packages

Set `state = "absent"` to remove a capability. Deleting its entry leaves it
installed. mise does not support `import` or `prune` for capabilities.
