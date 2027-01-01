Describe 'worktree_name template filter' {
    BeforeAll {
        $script:OriginalDir = Get-Location
        # Saved here, restored in AfterAll: Pester runs every suite in one process, so removing an
        # inherited value would leave the next suite without it.
        $script:OriginalTrusted = [Environment]::GetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', 'Process')
        $script:TestRoot = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        $script:Repo = Join-Path $script:TestRoot 'repo'
        New-Item -ItemType Directory -Path $script:Repo | Out-Null
        $env:MISE_TRUSTED_CONFIG_PATHS = $script:TestRoot
        Set-Location $script:Repo
        git init -q 2>&1 | Out-Null
        @'
[env]
PGDATABASE = "app_{{ config_root | worktree_name }}"
'@ | Out-File -Encoding ascii 'mise.toml'
        git add mise.toml 2>&1 | Out-Null
        git -c user.email=e2e@example.com -c user.name=e2e commit -qm init 2>&1 | Out-Null
        git worktree add -q ../fix-login 2>&1 | Out-Null
        git worktree add -q ../Fix_Login 2>&1 | Out-Null

        function script:Get-DatabaseName([string]$Checkout) {
            Set-Location (Join-Path $script:TestRoot $Checkout)
            (mise env --json | Out-String | ConvertFrom-Json).PGDATABASE
        }
    }

    AfterAll {
        Set-Location $script:OriginalDir
        if ($null -eq $script:OriginalTrusted) {
            Remove-Item Env:MISE_TRUSTED_CONFIG_PATHS -ErrorAction Ignore
        } else {
            [Environment]::SetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', $script:OriginalTrusted, 'Process')
        }
    }

    It 'gives the main checkout main' {
        Get-DatabaseName 'repo' | Should -BeExactly 'app_main'
    }

    It 'gives a worktree its directory name' {
        Get-DatabaseName 'fix-login' | Should -BeExactly 'app_fix_login'
    }

    It 'adds a hash to a name another worktree could have' {
        Get-DatabaseName 'Fix_Login' | Should -MatchExactly '^app_fix_login_[0-9a-f]{8}$'
    }
}
