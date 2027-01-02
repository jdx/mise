BeforeDiscovery {
    $script:isAdministrator = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    $script:hasCopy = 'mise', 'mise-pull' | Where-Object { Test-Path "$env:ProgramFiles\$_\mise.exe" }
    $script:hasCopy = [bool]$hasCopy
}

Describe 'bootstrap pull' {
    BeforeAll {
        $script:dir = Join-Path $env:ProgramData "bootstrap pull & test $([guid]::NewGuid())"
        $script:key = Join-Path $TestDrive 'ops'
        $script:signers = Join-Path $TestDrive 'allowed_signers'
        ssh-keygen -q -t ed25519 -N '' -f $key
        $LASTEXITCODE | Should -Be 0
        "ops@example.com $(Get-Content "$key.pub")" | Set-Content $signers -Encoding utf8NoBOM
    }

    It 'refuses Unix accounts before writing the pin' {
        $output = mise bootstrap pull install --no-service --dir $dir --repo https://example.invalid/fleet.git --allowed-signers $signers --user admin 2>&1 | Out-String
        $LASTEXITCODE | Should -Not -Be 0
        $output | Should -Match 'user is not supported'
        Test-Path $dir | Should -BeFalse
    }

    It 'hands the run over to the mise it updated' {
        # a stand-in for the pinned mise that fakes the release
        $bin = Join-Path $env:ProgramFiles "mise pull $([guid]::NewGuid())"
        $exe = Join-Path $bin 'mise.exe'
        $repo = Join-Path $dir 'source'
        try {
            New-Item -ItemType Directory -Path $bin | Out-Null
            icacls $bin /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' | Out-Null
            '1.0.0' | Set-Content (Join-Path $bin 'version')
            (Get-Command mise.exe).Source | Set-Content (Join-Path $bin 'real')
            # Windows PowerShell can compile an executable, PowerShell 7 cannot
            $source = Join-Path $TestDrive 'stand-in.cs'
            @'
using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
static class StandIn {
    static int Main(string[] args) {
        var dir = AppDomain.CurrentDomain.BaseDirectory;
        Func<string, string> read = name => File.ReadAllText(Path.Combine(dir, name)).Trim();
        var version = read("version");
        if (args[0] == "--version") { Console.WriteLine(version + " test"); return 0; }
        File.AppendAllText(Path.Combine(dir, "calls"), version + " " + string.Join(" ", args.Take(3)) + "\n");
        if (args[0] == "self-update") { File.WriteAllText(Path.Combine(dir, "version"), "2.0.0"); return 0; }
        var line = string.Join(" ", args.Select(arg => "\"" + arg + "\""));
        var mise = Process.Start(new ProcessStartInfo(read("real"), line) { UseShellExecute = false });
        mise.WaitForExit();
        return mise.ExitCode;
    }
}
'@ | Set-Content $source
            powershell.exe -NoProfile -Command "Add-Type -Path '$source' -OutputAssembly '$exe' -OutputType ConsoleApplication"
            $LASTEXITCODE | Should -Be 0
            icacls $bin /setowner '*S-1-5-32-544' /T | Out-Null
            $LASTEXITCODE | Should -Be 0

            mise bootstrap pull install --dir $dir --repo $repo --allowed-signers $signers --mise-bin $exe --self-update --no-service
            $LASTEXITCODE | Should -Be 0
            git init -q -b main $repo
            git -C $repo config user.name ops
            git -C $repo config user.email ops@example.com
            git -C $repo config gpg.format ssh
            '[tasks.bootstrap]', "run = 'echo applied'" | Set-Content (Join-Path $repo 'mise.toml') -Encoding utf8NoBOM
            git -C $repo add mise.toml
            git -C $repo -c "user.signingkey=$($key.Replace('\', '/'))" commit -qS -m signed
            $LASTEXITCODE | Should -Be 0
            icacls $repo /setowner '*S-1-5-32-544' /T | Out-Null

            mise bootstrap pull run --dir $dir
            $LASTEXITCODE | Should -Be 0 -Because (Get-Content (Join-Path $dir 'pull.log') -Raw)
            (Get-Content (Join-Path $bin 'calls')).Trim() | Should -Be @(
                '1.0.0 self-update --yes', '2.0.0 bootstrap pull run', '2.0.0 bootstrap --yes'
            )
            $state = (mise bootstrap pull status --dir $dir --json | ConvertFrom-Json).state
            $state.good_commit | Should -Be (git -C $repo rev-parse HEAD)
            $state.last_apply.mise_version | Should -Be '2.0.0'
            $state.last_apply.mise_updated_from | Should -Be '1.0.0'
            $state.reapply_pending | Should -BeNullOrEmpty

            # the exit status of the mise that took over is the run's own
            '1.0.0' | Set-Content (Join-Path $bin 'version')
            '[tasks.bootstrap]', "run = 'exit 3'" | Set-Content (Join-Path $repo 'mise.toml') -Encoding utf8NoBOM
            git -C $repo -c "user.signingkey=$($key.Replace('\', '/'))" commit -qaS -m broken
            icacls $repo /setowner '*S-1-5-32-544' /T | Out-Null
            mise bootstrap pull run --dir $dir
            $LASTEXITCODE | Should -Not -Be 0
            $state = (mise bootstrap pull status --dir $dir --json | ConvertFrom-Json).state
            $state.last_run.outcome | Should -Be 'failed'
            $state.failures | Should -Be 1
        } finally {
            if (Test-Path (Join-Path $dir 'pull.toml')) {
                mise bootstrap pull uninstall --dir $dir --purge
            }
            Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue
            Remove-Item -LiteralPath $bin -Recurse -Force -ErrorAction SilentlyContinue
        }
    }

    # These directories pass the check of what is above the executable, so this
    # runs the real check without touching Program Files. On the hosted image
    # users can change Windows\Temp.
    Context 'with a mise that others can change' -Skip:(-not $isAdministrator) {
        BeforeAll {
            $parent = if ($env:RUNNER_ENVIRONMENT -eq 'github-hosted') { $env:ProgramData } else { Join-Path $env:SystemRoot 'Temp' }
            $script:root = Join-Path $parent "mise pull $([guid]::NewGuid())"
            New-Item -ItemType Directory -Path $root | Out-Null
            icacls $root /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX' | Out-Null
            $LASTEXITCODE | Should -Be 0
            $script:programFiles = [Environment]::GetFolderPath('ProgramFiles')

            function New-Copy([string] $Name) {
                $copy = Join-Path $root "$Name\mise.exe"
                New-Item -ItemType Directory -Path (Split-Path $copy) -Force | Out-Null
                Copy-Item (Get-Command mise.exe).Source $copy
                icacls $root /setowner '*S-1-5-32-544' /T | Out-Null
                $copy
            }
            # --dry-run checks the executable and writes nothing
            function Get-Install([string] $Exe) {
                Push-Location $TestDrive
                try {
                    (mise bootstrap pull install --dry-run --dir $dir --repo https://example.invalid/fleet.git --allowed-signers .\allowed_signers --env 'win ci' --mise-bin $Exe 2>&1 | Out-String -Width 4096)
                } finally { Pop-Location }
            }
            # the printed commands, which are indented, with another directory
            # in place of Program Files
            function Get-Commands([string] $Message, [string] $Directory) {
                # a backtrace can follow the message
                $Message = ($Message -split 'Your own mise stays as it is')[0]
                $lines = $Message -split "`r?`n" | Where-Object { $_ -match '^  \S' } | ForEach-Object { $_.Trim() }
                ($lines -join "`r`n").Replace($programFiles, $Directory)
            }
            # as in a new window: Windows PowerShell, without a profile
            function Invoke-Commands([string] $Commands) {
                $file = Join-Path $TestDrive 'commands.ps1'
                "`$ErrorActionPreference = 'Stop'`r`n$Commands" | Set-Content $file -Encoding utf8BOM
                powershell.exe -NoProfile -ExecutionPolicy Bypass -File $file 2>&1 | Out-String -Width 4096
            }
        }

        AfterAll {
            Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
        }

        It 'accepts a protected executable' {
            $output = Get-Install (New-Copy 'protected')
            $LASTEXITCODE | Should -Be 0 -Because $output
            $output | Should -Not -Match 'only administrators may be able to change'
        }

        It 'refuses a file that users can change' {
            $exe = New-Copy 'writable file'
            icacls $exe /grant '*S-1-5-32-545:M' | Out-Null
            $output = Get-Install $exe
            $LASTEXITCODE | Should -Not -Be 0
            $output | Should -Match "may be able to change $([regex]::Escape($exe)): refusing $([regex]::Escape($exe)):"
            $output | Should -Match 'pull.html#windows-protected-mise'
        }

        It 'refuses a directory that users can change' {
            $exe = New-Copy 'writable parent'
            $parent = Split-Path $exe
            # not inherited by the file, which stays protected itself
            icacls $parent /grant '*S-1-5-32-545:M' | Out-Null
            $output = Get-Install $exe
            $LASTEXITCODE | Should -Not -Be 0
            $output | Should -Match "may be able to change $([regex]::Escape($exe)): refusing $([regex]::Escape($parent)):"
        }

        # It prints other commands on a machine that already has one of the copies.
        It 'prints commands that install a protected copy and continue with it' -Skip:$hasCopy {
            $output = Get-Install (Get-Command mise.exe).Source
            $LASTEXITCODE | Should -Not -Be 0
            $target = Join-Path $root "it's here"
            New-Item -ItemType Directory -Path $target | Out-Null
            # an existing folder that is not administrator-owned would be refused
            icacls $target /setowner '*S-1-5-32-544' | Out-Null
            $commands = Get-Commands $output $target.Replace("'", "''")
            # the version under test may not be released yet
            $commands = $commands -replace "'v[0-9.]+'", "'v2026.12.23'"
            $commands | Should -Match 'mise.run/powershell'
            $path = (Get-ItemProperty HKCU:\Environment).Path
            $commands -match '(?s)^(.*)(Set-Location .*)$' | Should -BeTrue
            $install, $continue = $Matches[1], $Matches[2]
            $ran = Invoke-Commands $install
            $LASTEXITCODE | Should -Be 0 -Because $ran
            $ran | Should -Match '2026\.12\.23'
            (Get-ItemProperty HKCU:\Environment).Path | Should -BeExactly $path

            $exe = Get-ChildItem $target -Recurse -Filter mise.exe
            @($exe).Count | Should -Be 1
            foreach ($item in $exe, $exe.Directory, (Get-Item (Join-Path $exe.Directory 'mise-shim.exe'))) {
                $acl = Get-Acl -LiteralPath $item.FullName
                $acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value | Should -Be 'S-1-5-32-544'
                $acl.GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier]) |
                    Where-Object { $_.FileSystemRights -ne 'ReadAndExecute, Synchronize' } |
                    ForEach-Object { $_.IdentityReference.Value } | Sort-Object -Unique |
                    Should -Be 'S-1-5-18', 'S-1-5-32-544'
            }
            # the work directory is gone
            Get-ChildItem $exe.Directory -Directory | ForEach-Object Name | Should -BeNullOrEmpty

            # The rest is this install again, which accepts that path. Run it
            # with the mise under test: the release can be older than pull
            # mode on Windows.
            Copy-Item (Get-Command mise.exe).Source $exe.FullName -Force
            $ran = Invoke-Commands "$continue`r`nexit `$LASTEXITCODE"
            $LASTEXITCODE | Should -Be 0 -Because $ran
            $ran | Should -Match 'would register and start scheduled task'
            $ran | Should -Match 'win ci'
        }

        It 'documents a hook script that installs the copy and refuses an unsafe one' {
            $docs = Get-Content "$PSScriptRoot\..\docs\bootstrap\pull.md" -Raw
            $docs -match '(?s)```powershell \[scripts/protected-mise\.ps1\]\r?\n(.*?)```' | Should -BeTrue
            $target = Join-Path $root 'hook'
            New-Item -ItemType Directory -Path $target | Out-Null
            icacls $target /setowner '*S-1-5-32-544' | Out-Null
            $lookup = "[Environment]::GetFolderPath('ProgramFiles')"
            $Matches[1].Contains($lookup) | Should -BeTrue
            $script = $Matches[1].Replace($lookup, "'$target'")

            $ran = Invoke-Commands $script
            $LASTEXITCODE | Should -Be 0 -Because $ran
            $exe = Join-Path $target 'mise\mise.exe'
            & $exe --version | Should -Match 'windows'
            # a second run keeps it, whatever version the window has set
            $version = $env:MISE_VERSION
            $env:MISE_VERSION = 'v0.0.1'
            try { $ran = Invoke-Commands $script } finally { $env:MISE_VERSION = $version }
            $LASTEXITCODE | Should -Be 0 -Because $ran

            icacls $exe /grant '*S-1-5-32-545:M' | Out-Null
            $ran = Invoke-Commands $script
            $LASTEXITCODE | Should -Not -Be 0
            $ran | Should -Match 'others can change'

            # no access list at all lets everyone change it
            Add-Type -Namespace MiseTest -Name Security -MemberDefinition '[DllImport("advapi32.dll", CharSet = CharSet.Unicode)] public static extern uint SetNamedSecurityInfoW(string name, int type, uint info, IntPtr owner, IntPtr group, IntPtr dacl, IntPtr sacl);'
            [MiseTest.Security]::SetNamedSecurityInfoW($exe, 1, 4, [IntPtr]::Zero, [IntPtr]::Zero, [IntPtr]::Zero, [IntPtr]::Zero) | Should -Be 0
            $ran = Invoke-Commands $script
            $LASTEXITCODE | Should -Not -Be 0
            $ran | Should -Match 'others can change'

            # a directory that someone made there without an access list of its own
            Remove-Item -LiteralPath (Split-Path $exe) -Recurse -Force
            New-Item -ItemType Directory -Path (Split-Path $exe) | Out-Null
            icacls (Split-Path $exe) /setowner '*S-1-5-32-544' | Out-Null
            $ran = Invoke-Commands $script
            $LASTEXITCODE | Should -Not -Be 0
            $ran | Should -Match 'new files in it'
            # and it left nothing behind
            Get-ChildItem (Split-Path $exe) -Directory | ForEach-Object Name | Should -BeNullOrEmpty
        }
    }

    # Only register a SYSTEM task on a disposable hosted runner.
    It 'starts a signed pull, rejects unsigned updates and removes the task' -Skip:($env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
        $bin = Join-Path $env:ProgramFiles "mise pull $([guid]::NewGuid())"
        $exe = Join-Path $bin 'mise.exe'
        $repo = Join-Path $dir 'source'
        try {
            New-Item -ItemType Directory -Path $bin | Out-Null
            # The hosted image can inherit a write grant for the creating
            # account. Changing the owner alone leaves that grant intact.
            icacls $bin /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' | Out-Null
            $LASTEXITCODE | Should -Be 0
            Copy-Item (Get-Command mise.exe).Source $exe
            icacls $bin /setowner '*S-1-5-32-544' /T | Out-Null
            $LASTEXITCODE | Should -Be 0

            # Install manually first so the source inherits the same restricted ACL.
            mise bootstrap pull install --dir $dir --repo $repo --allowed-signers $signers --mise-bin $exe --no-service
            $LASTEXITCODE | Should -Be 0
            (Get-Acl $dir).AreAccessRulesProtected | Should -BeTrue
            $inputs = @(Get-ChildItem $dir -File -Include 'pull.toml', 'allowed_signers.*' -Recurse)
            $inputs.Count | Should -Be 2
            foreach ($file in $inputs) {
                (Get-Acl $file.FullName).GetOwner([System.Security.Principal.SecurityIdentifier]).Value | Should -Be 'S-1-5-32-544'
            }
            (mise bootstrap pull status --dir $dir --json | ConvertFrom-Json).service.Count | Should -Be 0
            git init -q -b main $repo
            git -C $repo config user.name ops
            git -C $repo config user.email ops@example.com
            git -C $repo config gpg.format ssh
            '[tasks.bootstrap]', "run = 'echo applied'" | Set-Content (Join-Path $repo 'mise.toml') -Encoding utf8NoBOM
            git -C $repo add mise.toml
            git -C $repo -c "user.signingkey=$($key.Replace('\', '/'))" commit -qS -m signed
            $LASTEXITCODE | Should -Be 0
            $good = git -C $repo rev-parse HEAD
            # The source is operator-provided. Give it the same machine owner
            # required of every local repository fetched by SYSTEM.
            icacls $repo /setowner '*S-1-5-32-544' /T | Out-Null
            $LASTEXITCODE | Should -Be 0

            mise bootstrap pull install --dir $dir --interval 15m
            $LASTEXITCODE | Should -Be 0
            $state = Join-Path $dir 'state.json'
            $deadline = (Get-Date).AddSeconds(120)
            while (!(Test-Path $state) -and (Get-Date) -lt $deadline) {
                Start-Sleep -Milliseconds 500
            }
            $status = mise bootstrap pull status --dir $dir --json | ConvertFrom-Json
            $status.service[0] | Should -Match 'mise-bootstrap-pull-'
            $status.state.good_commit | Should -Be $good -Because (Get-Content (Join-Path $dir 'pull.log') -Raw)
            # A manual run must reuse the task's checkout even when Git sees
            # the owner as SYSTEM instead of the Administrators group.
            icacls (Join-Path $dir 'checkout') /setowner '*S-1-5-18' /T | Out-Null
            $LASTEXITCODE | Should -Be 0
            git -C $repo commit --allow-empty --no-gpg-sign -qm unsigned
            $LASTEXITCODE | Should -Be 0
            mise bootstrap pull run --dir $dir 2>&1 | Out-Null
            $LASTEXITCODE | Should -Not -Be 0
            $status = mise bootstrap pull status --dir $dir --json | ConvertFrom-Json
            $status.state.last_error.outcome | Should -Be 'rejected'
            $status.state.good_commit | Should -Be $good

            mise bootstrap pull uninstall --dir $dir
            $LASTEXITCODE | Should -Be 0
            (mise bootstrap pull status --dir $dir --json | ConvertFrom-Json).service.Count | Should -Be 0
            mise bootstrap pull uninstall --dir $dir --purge
            $LASTEXITCODE | Should -Be 0
            Test-Path $dir | Should -BeFalse
        } finally {
            if (Test-Path (Join-Path $dir 'pull.toml')) {
                mise bootstrap pull uninstall --dir $dir --purge
            }
            Remove-Item -LiteralPath $bin -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}
