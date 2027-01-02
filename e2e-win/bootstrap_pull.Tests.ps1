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
