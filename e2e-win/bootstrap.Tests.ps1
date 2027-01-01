$script:WingetReady = $false
$wingetCommand = Get-Command winget -ErrorAction Ignore
if ($wingetCommand) {
    & $wingetCommand.Source list --id Microsoft.AppInstaller --exact --disable-interactivity *> $null
    $script:WingetReady = $LASTEXITCODE -eq 0
}

$script:ChocoReady = [bool](Get-Command choco -ErrorAction Ignore)

$script:ScoopReady = $false
$scoopCommand = Get-Command scoop -ErrorAction Ignore
if ($scoopCommand) {
    & $scoopCommand.Source export *> $null
    $script:ScoopReady = $LASTEXITCODE -eq 0
}

Describe 'bootstrap' {
    BeforeAll {
        $script:OriginalDir = Get-Location
        Set-Location TestDrive:

        $script:OriginalTrusted = [Environment]::GetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', 'Process')
        $env:MISE_TRUSTED_CONFIG_PATHS = $TestDrive

        $script:RepoTarget = (Join-Path $TestDrive 'repo') -replace '\\', '/'
        $script:FileTarget = (Join-Path $TestDrive 'managed') -replace '\\', '/'
    }

    BeforeEach {
        @"
[bootstrap.repos]
"$script:RepoTarget" = { url = "https://example.invalid/repo.git" }
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
    }

    AfterAll {
        Set-Location $script:OriginalDir
        if ($null -eq $script:OriginalTrusted) {
            Remove-Item Env:MISE_TRUSTED_CONFIG_PATHS -ErrorAction Ignore
        } else {
            [Environment]::SetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', $script:OriginalTrusted, 'Process')
        }
    }

    It 'allows aggregate commands when no system files are configured' {
        mise bootstrap --dry-run 2>&1 | Out-String | Out-Null
        $LASTEXITCODE | Should -Be 0

        mise bootstrap status 2>&1 | Out-String | Out-Null
        $LASTEXITCODE | Should -Be 0

        mise bootstrap plan 2>&1 | Out-String | Out-Null
        $LASTEXITCODE | Should -Be 0
    }

    Context 'system files' {
        BeforeAll {
            $script:Me = [Security.Principal.WindowsIdentity]::GetCurrent()
            $script:Elevated = [Security.Principal.WindowsPrincipal]::new($script:Me).IsInRole(
                [Security.Principal.WindowsBuiltInRole]::Administrator)
            $script:FilesDir = (Join-Path $TestDrive 'files') -replace '\\', '/'
            $script:FilesConfig = @"
[bootstrap.directories."$script:FilesDir"]
acl = { "$($script:Me.User.Value)" = "full", "S-1-5-32-545" = "read" }

[bootstrap.files."$script:FilesDir/secret"]
content = "secret"
acl = { "$($script:Me.User.Value)" = "full" }

[bootstrap.files."$script:FilesDir/inherited"]
content = "shared"
"@
            # Account, access, and whether the entry is inherited, one line per entry.
            function Get-Access($Path) {
                (Get-Acl $Path).GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]) |
                    ForEach-Object { "$($_.IdentityReference.Value) $($_.FileSystemRights) $($_.IsInherited)" } |
                    Sort-Object
            }
        }

        BeforeEach {
            $script:FilesConfig | Out-File -FilePath mise.toml -Encoding utf8NoBOM
        }

        It 'writes files and directories with their access, once' {
            $out = mise bootstrap files apply --dry-run 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0
            $out | Should -BeLike '*would *secret*'
            $script:FilesDir | Should -Not -Exist

            mise bootstrap files status --missing 2>&1 | Out-Null
            $LASTEXITCODE | Should -Be 1

            $out = mise bootstrap files apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            Get-Content -Raw "$script:FilesDir/secret" | Should -BeExactly 'secret'
            Get-Content -Raw "$script:FilesDir/inherited" | Should -BeExactly 'shared'

            $me = $script:Me.User.Value
            Get-Access "$script:FilesDir/secret" | Should -Be @("$me FullControl False")
            Get-Access $script:FilesDir | Should -Be (@(
                "S-1-5-32-545 ReadAndExecute, Synchronize False", "$me FullControl False") | Sort-Object)
            Get-Access "$script:FilesDir/inherited" | Should -Be (@(
                "S-1-5-32-545 ReadAndExecute, Synchronize True", "$me FullControl True") | Sort-Object)

            $out = mise bootstrap files status --missing 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            mise bootstrap plan --detailed-exitcode 2>&1 | Out-Null
            $LASTEXITCODE | Should -Be 0
        }

        It 'repairs changed permissions and removes files' {
            $out = mise bootstrap files apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            icacls ($script:FilesDir + '/secret' -replace '/', '\') /grant '*S-1-5-32-545:(R)' | Out-Null
            $LASTEXITCODE | Should -Be 0
            mise bootstrap files status --missing 2>&1 | Out-Null
            $LASTEXITCODE | Should -Be 1
            $out = mise bootstrap files apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            Get-Access "$script:FilesDir/secret" | Should -Be @("$($script:Me.User.Value) FullControl False")

            @"
[bootstrap.directories."$script:FilesDir"]
state = "absent"
recursive = true
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap files apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $script:FilesDir | Should -Not -Exist
        }

        It 'refuses mode and accounts that do not exist' {
            @"
[bootstrap.files."$script:FileTarget"]
content = "managed"
mode = "0600"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap files apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Not -Be 0
            $out | Should -BeLike '*Windows has no mode*'

            @"
[bootstrap.files."$script:FileTarget"]
content = "managed"
owner = "mise-no-such-account"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap files apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Not -Be 0
            $out | Should -BeLike '*mise-no-such-account*does not exist*'
            $script:FileTarget | Should -Not -Exist
        }

        It 'sets another owner only as administrator' {
            @"
[bootstrap.files."$script:FileTarget"]
content = "managed"
owner = "S-1-5-18"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

            $plan = mise bootstrap plan 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $plan
            $out = mise bootstrap files apply --yes 2>&1 | Out-String
            if ($script:Elevated) {
                $LASTEXITCODE | Should -Be 0 -Because $out
                (Get-Acl $script:FileTarget).GetOwner([Security.Principal.SecurityIdentifier]).Value |
                    Should -Be 'S-1-5-18'
            } else {
                $LASTEXITCODE | Should -Not -Be 0
                $plan | Should -BeLike '*needs administrator*'
                $out | Should -BeLike '*Run as administrator*'
                $script:FileTarget | Should -Not -Exist
            }
        }
    }

    It 'skips a Linux firewall in aggregate commands but rejects firewall apply' {
        @"
[bootstrap.linux.firewall]
backend = "nftables"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap --dry-run 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*ignoring `[bootstrap.linux.firewall`] on non-Linux host*'

        $out = mise bootstrap plan 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*ignoring `[bootstrap.linux.firewall`] on non-Linux host*'

        $out = mise bootstrap firewall apply --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Not -Be 0
        $out | Should -BeLike '*use `[bootstrap.windows.firewall`]*'
    }

    Context 'machine environment' {
        BeforeAll {
            $script:EnvironmentKey = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
            function Get-MachineValue($name) {
                (Get-Item $script:EnvironmentKey).GetValue($name, $null, 'DoNotExpandEnvironmentNames')
            }
            function Get-EnvironmentPlan {
                $plan = mise bootstrap plan --json 2>$null | ConvertFrom-Json
                $plan.resources | Where-Object { $_.id.kind -in 'windows-environment', 'windows-path' }
            }
        }

        It 'compares variables and Path entries' {
            @'
[bootstrap.windows.environment]
path = ['%SystemRoot%/system32/', 'C:\mise-e2e\none']
variables = { MISE_E2E_NONE = false, MISE_E2E_NEW = "a" }
'@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $path = Get-MachineValue Path
            $plan = Get-EnvironmentPlan
            ($plan | Where-Object { $_.id.name -eq 'MISE_E2E_NONE' }).action | Should -Be 'noop'
            ($plan | Where-Object { $_.id.name -eq 'MISE_E2E_NEW' }).action | Should -Be 'create'
            ($plan | Where-Object { $_.id.name -eq '%SystemRoot%/system32/' }).action | Should -Be 'noop'
            ($plan | Where-Object { $_.id.name -eq 'C:\mise-e2e\none' }).action | Should -Be 'create'

            $out = mise bootstrap --dry-run --only windows-environment 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $out | Should -BeLike '*would change MISE_E2E_NEW*'
            Get-MachineValue MISE_E2E_NEW | Should -BeNullOrEmpty
            Get-MachineValue Path | Should -BeExactly $path
        }

        It 'refuses to replace the Path' {
            @'
[bootstrap.windows.environment.variables]
PATH = 'C:\mise-e2e'
'@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap --dry-run --only windows-environment 2>&1 | Out-String
            $LASTEXITCODE | Should -Not -Be 0
            $out | Should -BeLike '*list the directories to add*'
        }

        It 'sets and removes variables and adds Path entries' {
            # Only on a hosted runner, which is thrown away afterwards.
            if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
                Set-ItResult -Skipped -Because 'it changes the computer'; return
            }
            $path = Get-MachineValue Path
            $key = Get-Item $script:EnvironmentKey
            $kind = $key.GetValueKind('Path')
            try {
                @'
[bootstrap.windows.environment]
path = ['%ProgramFiles%\mise-e2e', 'C:\mise-e2e\bin']
variables = { MISE_E2E_TEXT = 'a b', MISE_E2E_NUMBER = 1, MISE_E2E_EXPAND = '%SystemRoot%\x' }
'@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
                $out = mise bootstrap --yes --only windows-environment 2>&1 | Out-String
                $LASTEXITCODE | Should -Be 0 -Because $out
                [Environment]::GetEnvironmentVariable('MISE_E2E_TEXT', 'Machine') | Should -BeExactly 'a b'
                [Environment]::GetEnvironmentVariable('MISE_E2E_NUMBER', 'Machine') | Should -BeExactly '1'
                [Environment]::GetEnvironmentVariable('MISE_E2E_EXPAND', 'Machine') | Should -BeExactly "$env:SystemRoot\x"
                Get-MachineValue Path | Should -BeExactly "$($path.TrimEnd(';'));%ProgramFiles%\mise-e2e;C:\mise-e2e\bin"
                (Get-Item $script:EnvironmentKey).GetValueKind('Path') | Should -Be 'ExpandString'

                # A second run has nothing to do.
                (Get-EnvironmentPlan).action | Select-Object -Unique | Should -Be 'noop'

                @'
[bootstrap.windows.environment.variables]
mise_e2e_text = false
MISE_E2E_NUMBER = false
MISE_E2E_EXPAND = false
'@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
                $out = mise bootstrap --yes --only windows-environment 2>&1 | Out-String
                $LASTEXITCODE | Should -Be 0 -Because $out
                Get-MachineValue MISE_E2E_TEXT | Should -BeNullOrEmpty
                Get-MachineValue MISE_E2E_EXPAND | Should -BeNullOrEmpty
            } finally {
                Set-ItemProperty $script:EnvironmentKey -Name Path -Value $path -Type $kind
                'TEXT', 'NUMBER', 'EXPAND' | ForEach-Object {
                    Remove-ItemProperty $script:EnvironmentKey -Name "MISE_E2E_$_" -ErrorAction SilentlyContinue
                }
            }
        }
    }

    Context 'host settings' {
        It 'compares the computer name and the time zone' {
            $name = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters').'NV Hostname'
            @"
[bootstrap.settings.host]
hostname = "$($name.ToLower())"
timezone = "Mise/Nowhere"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $status = mise bootstrap settings status host --json | ConvertFrom-Json
            ($status | Where-Object key -EQ hostname).state | Should -Be 'set'
            ($status | Where-Object key -EQ timezone).state | Should -BeLike 'unknown*Windows has no time zone*'
            $out = mise bootstrap settings apply host --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Not -Be 0
            $out | Should -BeLike '*Windows has no time zone for Mise/Nowhere*'
        }

        It 'sets the computer name and the time zone' {
            # Only on a hosted runner, which is thrown away afterwards.
            if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
                Set-ItResult -Skipped -Because 'it changes the computer'; return
            }
            $zone = (Get-TimeZone).Id
            $parameters = 'HKLM:\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters'
            $name = (Get-ItemProperty $parameters).'NV Hostname'
            try {
                @"
[bootstrap.settings.host]
hostname = "mise-e2e"
timezone = "Asia/Tokyo"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
                $out = mise bootstrap --yes --only settings 2>&1 | Out-String
                $LASTEXITCODE | Should -Be 0 -Because $out
                $out | Should -BeLike '*restart the computer*mise-e2e*'
                (Get-ItemProperty $parameters).'NV Hostname' | Should -Be 'mise-e2e'
                tzutil /g | Should -Be 'Tokyo Standard Time'

                # Before the restart too, there is nothing left to do.
                $plan = mise bootstrap plan --json 2>$null | ConvertFrom-Json
                ($plan.resources | Where-Object { $_.id.kind -eq 'host' }).action | Should -Be @('noop', 'noop')
            } finally {
                # Rename-Computer refuses the name that is still in use until a restart.
                @"
[bootstrap.settings.host]
hostname = "$name"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
                mise bootstrap --yes --only settings 2>&1 | Out-Null
                Set-TimeZone -Id $zone
                (Get-ItemProperty $parameters).'NV Hostname' | Should -Be $name
            }
        }
    }

    Context 'firewall' {
        BeforeAll {
            $script:Hosted = $env:RUNNER_ENVIRONMENT -eq 'github-hosted'
        }

        AfterAll {
            if ($script:Hosted) {
                Remove-NetFirewallRule -Group 'mise bootstrap' -ErrorAction Ignore
                Set-NetFirewallProfile -Profile Domain, Private, Public -DefaultInboundAction NotConfigured
            }
        }

        It 'reads the firewall and plans a rule' {
            @"
[[bootstrap.windows.firewall.rules]]
name = "test-plan"
port = 45871
protocol = "tcp"
source = "192.0.2.0/24"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap --dry-run --only firewall 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $out | Should -BeLike '*would add firewall rule test-plan: incoming allow tcp port 45871 from 192.0.2.0/24*'
            $out = mise bootstrap --dry-run firewall apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $out | Should -BeLike '*would add firewall rule test-plan*'
            Get-NetFirewallRule -DisplayName 'mise: test-plan' -ErrorAction Ignore | Should -BeNullOrEmpty
        }

        It 'says that Linux keys do not apply' {
            @"
# schema: invalid
[bootstrap.windows.firewall]
default_incoming = "deny"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap firewall status 2>&1 | Out-String
            $LASTEXITCODE | Should -Not -Be 0
            $out | Should -BeLike '*does not support default_incoming*'
        }

        It 'adds, changes and removes its own rules' {
            # Only on a hosted runner, which is thrown away afterwards.
            if (-not $script:Hosted) { Set-ItResult -Skipped -Because 'it changes the firewall'; return }
            $apply = {
                $out = mise bootstrap firewall @args 2>&1 | Out-String
                $LASTEXITCODE | Should -Be 0 -Because $out
                $out
            }
            $count = @(Get-NetFirewallRule).Count
            @"
[[bootstrap.windows.firewall.rules]]
name = "test"
port = "45871-45880"
protocol = "tcp"
source = "192.0.2.0/24"
profiles = ["private", "public"]

[[bootstrap.windows.firewall.rules]]
name = "test-deny"
action = "deny"
program = "C:/Windows/System32/where.exe"
source = "2001:db8::/32"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            & $apply apply --yes | Out-Null
            $rule = Get-NetFirewallRule -DisplayName 'mise: test'
            $rule.Enabled | Should -Be 'True'
            $rule.Action | Should -Be 'Allow'
            $rule.Profile | Should -Be 'Private, Public'
            ($rule | Get-NetFirewallPortFilter).LocalPort | Should -Be '45871-45880'
            (Get-NetFirewallRule -DisplayName 'mise: test-deny').Action | Should -Be 'Block'
            & $apply apply --yes | Should -BeLike '*already converged*'

            # A change by hand is put right, and the rule is not added twice.
            Disable-NetFirewallRule -DisplayName 'mise: test'
            & $apply status | Should -BeLike '*update*'
            & $apply apply --yes | Out-Null
            @(Get-NetFirewallRule -DisplayName 'mise: test*').Count | Should -Be 2
            (Get-NetFirewallRule -DisplayName 'mise: test').Enabled | Should -Be 'True'

            Set-NetFirewallProfile -Profile Domain, Private, Public -DefaultInboundAction Allow
            & $apply status | Should -BeLike '*allows incoming traffic by default*'

            @"
[[bootstrap.windows.firewall.rules]]
name = "test"
state = "absent"

[[bootstrap.windows.firewall.rules]]
name = "test-deny"
state = "absent"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            & $apply apply --yes | Out-Null
            @(Get-NetFirewallRule).Count | Should -Be $count
            & $apply apply --yes | Should -BeLike '*already converged*'
        }
    }

    Context 'accounts' {
        BeforeAll {
            $script:Hosted = $env:RUNNER_ENVIRONMENT -eq 'github-hosted'
            function script:Get-Groups([string]$Name) {
                @(Get-LocalGroup | Where-Object {
                        (Get-LocalGroupMember $_ -ErrorAction Ignore).Name -contains "$env:COMPUTERNAME\$Name"
                    } | ForEach-Object Name | Sort-Object)
            }
        }

        AfterAll {
            if ($script:Hosted) {
                Remove-LocalUser mise-test-user -ErrorAction Ignore
                Remove-LocalGroup mise-test-group -ErrorAction Ignore
            }
        }

        It 'creates, changes and removes accounts' {
            # Only on a hosted runner, which is thrown away afterwards.
            if (-not $script:Hosted) { Set-ItResult -Skipped -Because 'it changes accounts'; return }
            $apply = {
                $out = mise bootstrap @args 2>&1 | Out-String
                $LASTEXITCODE | Should -Be 0 -Because $out
                $out
            }
            @"
[bootstrap.groups.mise-test-group]

[bootstrap.users.mise-test-user]
groups = ["S-1-5-32-545", "mise-test-group"]
comment = "mise test"

[bootstrap.files."$script:FileTarget"]
content = "managed"
owner = "mise-test-user"
acl = { Administrators = "full", mise-test-group = "read" }
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            & $apply --dry-run --only "accounts,files" | Should -BeLike '*would create user mise-test-user in *'
            Get-LocalUser mise-test-user -ErrorAction Ignore | Should -BeNullOrEmpty

            $plan = mise bootstrap plan --json | ConvertFrom-Json
            $file = $plan.resources | Where-Object { $_.id.kind -eq 'file' }
            @($file.depends_on.name | Sort-Object) | Should -Be @('mise-test-group', 'mise-test-user')

            & $apply --yes --only "accounts,files" | Out-Null
            $user = Get-LocalUser mise-test-user
            $user.Enabled | Should -BeTrue
            $user.FullName | Should -Be 'mise test'
            $user.PasswordRequired | Should -BeTrue
            Get-Groups mise-test-user | Should -Be @('mise-test-group', 'Users')
            (Get-Acl $script:FileTarget).Owner | Should -BeLike '*\mise-test-user'
            & $apply accounts apply --yes | Should -BeLike '*already converged*'

            @"
[bootstrap.users.mise-test-user]
groups = ["mise-test-group"]
exclusive_groups = true
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            & $apply accounts apply --yes | Out-Null
            Get-Groups mise-test-user | Should -Be @('mise-test-group')

            @"
[bootstrap.groups.mise-test-group]
state = "absent"

[bootstrap.users.mise-test-user]
state = "absent"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            & $apply accounts apply --yes | Out-Null
            Get-LocalUser mise-test-user -ErrorAction Ignore | Should -BeNullOrEmpty
            Get-LocalGroup mise-test-group -ErrorAction Ignore | Should -BeNullOrEmpty
            & $apply accounts apply --yes | Should -BeLike '*already converged*'
        }

        It 'leaves out accounts for Linux, unless asked for them' {
            @"
[bootstrap.groups.deploy]

[bootstrap.users.deploy]
group = "deploy"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap --dry-run --only accounts 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $out | Should -BeLike '*skipping user deploy*'
            $out | Should -Not -BeLike '*would create*'

            $out = mise bootstrap accounts apply --dry-run 2>&1 | Out-String
            $LASTEXITCODE | Should -Not -Be 0
            $out | Should -BeLike '*list its groups in groups*'
        }
    }

    Context 'services' {
        # These make and change services, so they only run on a hosted runner, which is thrown
        # away afterwards.
        BeforeAll {
            $script:Hosted = $env:RUNNER_ENVIRONMENT -eq 'github-hosted'
            if (-not $script:Hosted) { return }

            $source = @'
using System.ServiceProcess;
public class MiseTestService : ServiceBase {
    protected override void OnStart(string[] args) { }
    protected override void OnStop() { }
    public static void Main() { Run(new MiseTestService()); }
}
'@
            $script:ServiceExe = Join-Path $env:RUNNER_TEMP 'mise-test-service.exe'
            $source | Out-File -FilePath "$script:ServiceExe.cs" -Encoding utf8
            powershell.exe -NoProfile -Command "Add-Type -Path '$script:ServiceExe.cs' -ReferencedAssemblies System.ServiceProcess -OutputType ConsoleApplication -OutputAssembly '$script:ServiceExe'"
            if ($LASTEXITCODE -ne 0) { throw 'could not build the test service' }
            New-Service -Name mise-test -BinaryPathName $script:ServiceExe -StartupType Manual | Out-Null
            New-Service -Name mise-test-user -BinaryPathName $script:ServiceExe -StartupType Manual -DependsOn mise-test | Out-Null

            function script:Get-State([string]$Name) {
                $service = Get-CimInstance Win32_Service -Filter "Name='$Name'"
                "$($service.State) $($service.StartMode)"
            }

            function script:Get-ServiceProcess([string]$Name) {
                (Get-CimInstance Win32_Service -Filter "Name='$Name'").ProcessId
            }
        }

        AfterAll {
            if ($script:Hosted) {
                foreach ($name in 'mise-test-user', 'mise-test') {
                    Stop-Service -Name $name -Force -ErrorAction Ignore
                    sc.exe delete $name | Out-Null
                }
            }
        }

        It 'starts, stops and disables a service, once' {
            if (-not $script:Hosted) { Set-ItResult -Skipped -Because 'it changes services'; return }
            foreach ($step in @(
                    @{ Config = ''; State = 'Running Auto' },
                    @{ Config = 'enabled = false'; State = 'Running Manual' },
                    @{ Config = "state = 'stopped'`nenabled = false`nmasked = true"; State = 'Stopped Disabled' },
                    @{ Config = "state = 'unchanged'"; State = 'Stopped Auto' },
                    @{ Config = "enabled = false"; State = 'Running Manual' })) {
                "[bootstrap.services.mise-test]`n$($step.Config)" |
                    Out-File -FilePath mise.toml -Encoding utf8NoBOM
                $before = Get-State mise-test

                $out = mise bootstrap services apply --dry-run 2>&1 | Out-String
                $LASTEXITCODE | Should -Be 0 -Because $out
                $out | Should -BeLike '*would *service mise-test*'
                Get-State mise-test | Should -Be $before
                mise bootstrap services status --missing 2>&1 | Out-Null
                $LASTEXITCODE | Should -Be 1

                $out = mise bootstrap services apply --yes 2>&1 | Out-String
                $LASTEXITCODE | Should -Be 0 -Because $out
                Get-State mise-test | Should -Be $step.State

                $out = mise bootstrap services status --missing 2>&1 | Out-String
                $LASTEXITCODE | Should -Be 0 -Because $out
                $out = mise bootstrap services apply --yes 2>&1 | Out-String
                $out | Should -BeLike '*already converged*'
            }
        }

        It 'restarts a service, and what needs it, when a file changes' {
            if (-not $script:Hosted) { Set-ItResult -Skipped -Because 'it changes services'; return }
            Start-Service mise-test-user
            $before = 'mise-test', 'mise-test-user' | ForEach-Object { Get-ServiceProcess $_ }
            $before | Should -Not -Contain 0
            @"
[bootstrap.services.mise-test]
enabled = false

[bootstrap.files."$script:FileTarget"]
content = "one"
notify = ["mise-test"]
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

            $out = mise bootstrap --yes --only files,services 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $after = 'mise-test', 'mise-test-user' | ForEach-Object { Get-ServiceProcess $_ }
            $after | Should -Not -Contain 0
            $after[0] | Should -Not -Be $before[0]
            $after[1] | Should -Not -Be $before[1]

            # The file matches now, so nothing restarts again.
            $out = mise bootstrap --yes --only files,services 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            Get-ServiceProcess mise-test | Should -Be $after[0]
        }

        It 'holds a restart until its check passes' {
            if (-not $script:Hosted) { Set-ItResult -Skipped -Because 'it changes services'; return }
            Start-Service mise-test
            @"
[bootstrap.services.mise-test]
state = "stopped"
enabled = false
restart_when = { run = "exit 1", timeout = "1s", interval = "1s", on_timeout = "skip" }
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap services apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            Get-State mise-test | Should -Be 'Running Manual'
            $out = mise bootstrap services apply --yes --force-restart 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            Get-State mise-test | Should -Be 'Stopped Manual'
        }

        It 'does not restart a service while one that needs it is busy or disabled' {
            if (-not $script:Hosted) { Set-ItResult -Skipped -Because 'it changes services'; return }
            Set-Service mise-test-user -StartupType Manual
            Start-Service mise-test-user
            $before = Get-ServiceProcess mise-test-user
            $before | Should -Not -Be 0
            $config = @"
[bootstrap.services.mise-test]
enabled = false

[bootstrap.files."$script:FileTarget"]
content = "busy"
notify = ["mise-test"]
"@
            @"
$config

[bootstrap.services.mise-test-user]
enabled = false
restart_when = { run = "exit 1", timeout = "1s", interval = "1s", on_timeout = "skip" }
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap --yes --only files,services 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            Get-ServiceProcess mise-test-user | Should -Be $before

            # The restart is still to be made, and now nothing holds it but the startup type.
            $config | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            Set-Service mise-test-user -StartupType Disabled
            $out = mise bootstrap services apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Not -Be 0
            $out | Should -BeLike '*mise-test-user*disabled*'
            Get-ServiceProcess mise-test-user | Should -Be $before

            Set-Service mise-test-user -StartupType Manual
            $out = mise bootstrap services apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            Get-ServiceProcess mise-test-user | Should -Not -BeIn @(0, $before)
        }

        It 'leaves out a service that this computer does not have, unless asked for it' {
            @"
[bootstrap.services.mise-no-such-service]
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap --dry-run 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $out | Should -BeLike '*skipping mise-no-such-service: service not found*'

            $out = mise bootstrap plan 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $out | Should -BeLike '*service not found*'

            $out = mise bootstrap services apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Not -Be 0
            $out | Should -BeLike '*refusing unsafe change*mise-no-such-service*'
        }
    }

    It 'rejects services selected through bootstrap config roots' {
        $serviceRoot = Join-Path $TestDrive 'service-root'
        New-Item -ItemType Directory -Path $serviceRoot | Out-Null
        @"
[bootstrap.services.example]
state = "stopped"
enabled = false
"@ | Out-File -FilePath (Join-Path $serviceRoot 'mise.toml') -Encoding utf8NoBOM

        @"
[bootstrap]
config_roots = ["service-root"]
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap services apply --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Not -Be 0
        $out | Should -BeLike '*refusing unsafe change to bootstrap service*example*service not found*'
    }

    It 'reports an installed WinGet package' -Skip:(-not $script:WingetReady) {
        @"
[bootstrap.packages]
"winget:Microsoft.AppInstaller" = "latest"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap packages status 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*winget*Microsoft.AppInstaller*installed*'
    }

    It 'dry-runs WinGet source refresh and an exact package install' -Skip:(-not $script:WingetReady) {
        @"
[bootstrap.packages]
"winget:Mise.Does.Not.Exist.0123456789" = "latest"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap packages apply --manager winget --update --dry-run --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*winget source update --disable-interactivity*'
        $out | Should -BeLike '*winget install --id Mise.Does.Not.Exist.0123456789 --exact --silent --accept-source-agreements --accept-package-agreements --disable-interactivity*'
    }

    It 'passes WinGet version pins without interpreting them' -Skip:(-not $script:WingetReady) {
        @"
[bootstrap.packages]
"winget:Microsoft.AppInstaller" = "0.0-preview"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap packages apply --manager winget --dry-run --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*winget install --id Microsoft.AppInstaller --exact --version 0.0-preview --silent*'
    }

    It 'passes the scope, installer type and installer arguments to WinGet' -Skip:(-not $script:WingetReady) {
        @"
[bootstrap.packages]
"winget:Microsoft.AppInstaller" = { scope = "user" }
"winget:Mise.Does.Not.Exist.0123456789" = { scope = "machine", installer_type = "exe", override = "--quiet --wait" }
"winget:Mise.Bad.Scope" = { scope = "system" }
appinstaller = { names = { winget = "microsoft.appinstaller" }, scope = "machine" }
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap packages status 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*winget*Microsoft.AppInstaller*installed*'
        $out | Should -BeLike "*winget:Mise.Bad.Scope: invalid scope 'system'*"
        # a prefixed entry wins over an unprefixed one, also in another case
        $out | Should -BeLike "*'appinstaller' resolves to 'winget:microsoft.appinstaller', which another entry already declares*"

        $out = mise bootstrap packages apply --manager winget --dry-run --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike "*winget install --id Mise.Does.Not.Exist.0123456789 --exact --scope machine --installer-type exe --override '--quiet --wait' --silent*"
        $out | Should -Not -BeLike '*winget install --id Microsoft.AppInstaller*'
    }

    It 'reports a Scoop app that is not installed' -Skip:(-not $script:ScoopReady) {
        @"
[bootstrap.packages]
"scoop:mise-does-not-exist-0123456789" = "latest"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap packages status 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*scoop*mise-does-not-exist-0123456789*missing*'
    }

    It 'dry-runs a Scoop bucket add, source refresh, and install' -Skip:(-not $script:ScoopReady) {
        @"
[bootstrap.packages]
"scoop:mise-does-not-exist-0123456789/example-app" = "latest"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap packages apply --manager scoop --update --dry-run --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*scoop bucket add mise-does-not-exist-0123456789*'
        $out | Should -BeLike '*scoop update*'
        $out | Should -BeLike '*scoop install --no-update-scoop mise-does-not-exist-0123456789/example-app*'
    }

    It 'passes Scoop version pins without interpreting them' -Skip:(-not $script:ScoopReady) {
        @"
[bootstrap.packages]
"scoop:mise-does-not-exist-0123456789" = "0.0-preview"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap packages apply --manager scoop --dry-run --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*scoop install --no-update-scoop mise-does-not-exist-0123456789@0.0-preview*'
    }

    It 'reports a Chocolatey package that is not installed' -Skip:(-not $script:ChocoReady) {
        @"
[bootstrap.packages]
"choco:mise-does-not-exist-0123456789" = "latest"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap packages status 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*choco*mise-does-not-exist-0123456789*missing*'
    }

    Context 'Windows capabilities' {
        It 'reads the state and plans without changing anything' {
            @"
[bootstrap.packages]
"windows-capability:mise.DoesNotExist" = "latest"
"windows-capability:mise.DoesNotExist.Either~~~nl-NL~0.0.1.0" = { state = "absent" }
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

            $out = mise bootstrap packages status 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $out | Should -BeLike '*windows-capability*mise.DoesNotExist*missing*'

            $out = mise bootstrap packages apply --dry-run --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $out | Should -BeLike '*dism /Online /Add-Capability /CapabilityName:mise.DoesNotExist /NoRestart*'
            $out | Should -Not -BeLike '*Remove-Capability*'
        }

        # Changes the computer, so only where it is thrown away afterwards. Adding one again is left
        # out: Windows downloads it, which took twelve minutes.
        It 'removes a capability' -Skip:($env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
            $servicing = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing'
            $before = "$((Get-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0).State)"
            @"
[bootstrap.packages]
"windows-capability:openssh.server" = { state = "absent" }
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
            $out = mise bootstrap packages apply --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because "$before`: $out"
            $actual = "$((Get-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0).State)"
            $shown = "$before -> $actual"
            Write-Host "capability: $shown"
            # Windows can leave the last part of a change for the next restart.
            $actual | Should -BeIn 'NotPresent', 'UninstallPending' -Because "$shown`: $out"
            if ($actual -eq 'UninstallPending' -and $actual -ne $before) {
                $out | Should -BeLike '*needs a restart to finish*'
                # what mise looks at when DISM fails
                Test-Path "$servicing\RebootPending" | Should -BeTrue
            }

            # A change that waits for a restart counts as done, and is not made again.
            $out = mise bootstrap packages status --missing 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because "$shown`: $out"
            $plan = mise bootstrap plan --json 2>$null | ConvertFrom-Json
            $LASTEXITCODE | Should -Be 0 -Because $shown
            ($plan.resources | Where-Object { $_.id.kind -eq 'package' }).action | Should -Be 'noop' -Because $shown
            $out = mise bootstrap packages apply --dry-run --yes 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because "$shown`: $out"
            $out | Should -Not -BeLike '*dism*' -Because $shown
        }
    }

    It 'passes Chocolatey version pins without interpreting them' -Skip:(-not $script:ChocoReady) {
        @"
[bootstrap.packages]
"choco:mise-does-not-exist-0123456789" = "0.0-preview"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $out = mise bootstrap packages apply --manager choco --dry-run --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*choco install mise-does-not-exist-0123456789 --version 0.0-preview --allow-downgrade --yes*'
    }
}
