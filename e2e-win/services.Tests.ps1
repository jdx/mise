Describe 'bootstrap user services' {
    BeforeAll {
        $script:OriginalExperimental = [Environment]::GetEnvironmentVariable('MISE_EXPERIMENTAL', 'Process')
        $env:MISE_EXPERIMENTAL = '1'
        $script:OriginalDir = Get-Location
        Set-Location TestDrive:

        $script:OriginalTrusted = [Environment]::GetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', 'Process')
        $env:MISE_TRUSTED_CONFIG_PATHS = $TestDrive
        $script:Task = 'mise\mise-e2e-sleep'
    }

    AfterAll {
        if ($null -eq $script:OriginalExperimental) {
            Remove-Item Env:MISE_EXPERIMENTAL -ErrorAction Ignore
        } else {
            $env:MISE_EXPERIMENTAL = $script:OriginalExperimental
        }
        schtasks /delete /tn $script:Task /f 2>&1 | Out-Null
        Set-Location $script:OriginalDir
        if ($null -eq $script:OriginalTrusted) {
            Remove-Item Env:MISE_TRUSTED_CONFIG_PATHS -ErrorAction Ignore
        } else {
            [Environment]::SetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', $script:OriginalTrusted, 'Process')
        }
    }

    It 'renders and validates a user service without installing it' {
        @"
[bootstrap.services.agent]
scope = "user"
command = "C:\\Tools\\agent.exe --serve"
environment = { RUST_LOG = "info" }

[bootstrap.services.mise-history]
builtin = "history-watch"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        $json = mise bootstrap status --json 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $status = $json | ConvertFrom-Json
        $agent = $status.user_services | Where-Object { $_.name -eq 'agent' }
        # Task Scheduler's XML has no environment block, so a service that
        # sets one runs through mise, which applies it. Nothing the
        # declaration holds reaches a command line on the way: the
        # environment travels beside the definition, named by its digest.
        $agent.definition | Should -BeLike '*<Arguments>bootstrap __service-exec --launch *--digest * -- agent</Arguments>*'
        $agent.definition | Should -Not -BeLike '*cmd.exe*'
        $agent.definition | Should -Not -BeLike '*RUST_LOG*'
        $agent.current | Should -Be 'not installed'
        $history = $status.user_services | Where-Object { $_.name -eq 'mise-history' }
        $history.command | Should -BeLike '* dot watch'
        $history.definition | Should -BeLike '*<LogonTrigger>*'

        @"
[bootstrap.services.docker]
command = "dockerd"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
        $out = mise bootstrap services status 2>&1 | Out-String
        $LASTEXITCODE | Should -Not -Be 0
        # a regex: the backtick escapes wildcard characters in -BeLike patterns
        $out | Should -Match 'only applies to `scope = "user"` services'
    }

    It 'leaves out a service for other systems' {
        @"
[bootstrap.services.ssh-agent]
scope = "user"
os = ["linux"]
command = "ssh-agent -D -a %t/ssh-agent.socket"

[bootstrap.services.systemd-only]
os = ["linux"]

[bootstrap.services.agent]
scope = "user"
os = ["windows"]
command = "C:\\Tools\\agent.exe --serve"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        foreach ($arguments in 'status --json', 'status', 'plan --json', 'services status') {
            $out = mise bootstrap @($arguments -split ' ') 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0
            $out | Should -Match 'agent'
            $out | Should -Not -Match 'ssh-agent|systemd-only'
        }
        $out = mise bootstrap --only services --dry-run --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -Match 'agent'
        $out | Should -Not -Match 'ssh-agent|systemd-only'
    }

    It 'installs, runs, and removes a scheduled task' {
        @"
[bootstrap.services.mise-e2e-sleep]
scope = "user"
command = "powershell.exe -NoProfile -Command Start-Sleep 300"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        mise bootstrap services apply --yes 2>&1 | Out-String | Out-Null
        $LASTEXITCODE | Should -Be 0
        schtasks /query /tn $script:Task 2>&1 | Out-Null
        $LASTEXITCODE | Should -Be 0
        $deadline = (Get-Date).AddSeconds(20)
        do {
            $json = mise bootstrap services status --json | Out-String
            $LASTEXITCODE | Should -Be 0
            $status = @($json | ConvertFrom-Json)[0]
            if ($status.current -eq 'running') { break }
            Start-Sleep -Milliseconds 200
        } while ((Get-Date) -lt $deadline)
        $status.current | Should -Be 'running'
        $status.action | Should -Be 'noop'

        @"
[bootstrap.services.mise-e2e-sleep]
scope = "user"
command = "powershell.exe -NoProfile -Command Start-Sleep 300"
state = "absent"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
        $json = mise bootstrap services status --json | Out-String
        $LASTEXITCODE | Should -Be 0
        $status = @($json | ConvertFrom-Json)[0]
        $status.action | Should -Be 'remove'
        mise bootstrap services apply --yes 2>&1 | Out-String | Out-Null
        $LASTEXITCODE | Should -Be 0
        schtasks /query /tn $script:Task 2>&1 | Out-Null
        $LASTEXITCODE | Should -Not -Be 0

        @"
[bootstrap.services.mise-e2e-sleep]
scope = "user"
command = "powershell.exe -NoProfile -Command Start-Sleep 300"
"@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM
        mise bootstrap services apply --yes 2>&1 | Out-String | Out-Null
        $LASTEXITCODE | Should -Be 0
        "[tools]" | Out-File -FilePath mise.toml -Encoding utf8NoBOM
        $out = mise bootstrap services remove mise-e2e-sleep 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $out | Should -BeLike '*removed its Scheduled Task*'
        schtasks /query /tn $script:Task 2>&1 | Out-Null
        $LASTEXITCODE | Should -Not -Be 0
    }
}
