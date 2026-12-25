Describe 'dotfiles-copy-symlinks' {
    BeforeAll {
        $script:OriginalDir = Get-Location
        $script:TestRoot = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Path $script:TestRoot | Out-Null

        $script:OriginalTrusted = [Environment]::GetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', 'Process')
        $env:MISE_TRUSTED_CONFIG_PATHS = $script:TestRoot
        $script:OriginalStateDir = [Environment]::GetEnvironmentVariable('MISE_STATE_DIR', 'Process')

        # A `copy` entry whose source holds a file and a link to it; false when this runner may
        # not create links (Developer Mode or elevation). mklink, as Windows PowerShell's
        # New-Item needs elevation even with Developer Mode on.
        function script:New-Case([string]$Name, [string]$WindowsSymlinks) {
            $root = Join-Path $script:TestRoot $Name
            New-Item -ItemType Directory -Path (Join-Path $root 'source\real') -Force | Out-Null
            Set-Content -LiteralPath (Join-Path $root 'source\tool') -Value 'hi'
            Set-Content -LiteralPath (Join-Path $root 'source\real\S.md') -Value 's'
            $target = (Join-Path $root 'target') -replace '\\', '/'
            "[settings.dotfiles]`nwindows_symlinks = $WindowsSymlinks`n`n[dotfiles]`n`"$target`" = { source = `"source`", mode = `"copy`" }`n" |
                Out-File (Join-Path $root 'mise.toml') -Encoding ascii
            $env:MISE_STATE_DIR = Join-Path $root 'state'
            Set-Location $root
            cmd /c mklink "$root\source\alias" tool 2>&1 | Out-Null
            return $LASTEXITCODE -eq 0
        }
    }

    AfterAll {
        Set-Location $script:OriginalDir
        [Environment]::SetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', $script:OriginalTrusted, 'Process')
        [Environment]::SetEnvironmentVariable('MISE_STATE_DIR', $script:OriginalStateDir, 'Process')
    }

    It 'recreates links with dotfiles.windows_symlinks on' {
        if (-not (New-Case 'on' 'true')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        # sorts before the directory it leads to, so it is made while that is still missing
        cmd /c mklink /D source\link real 2>&1 | Out-Null
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath 'target\alias').LinkType | Should -Be 'SymbolicLink'
        Get-Content -LiteralPath 'target\alias' | Should -Be 'hi'
        (Get-Item -LiteralPath 'target\link').LinkType | Should -Be 'SymbolicLink'
        Get-Content -LiteralPath 'target\link\S.md' | Should -Be 's'
        mise dot status --missing
        $LASTEXITCODE | Should -Be 0
        mise dot unapply --yes
        $LASTEXITCODE | Should -Be 0
        Test-Path -LiteralPath 'target' | Should -BeFalse
    }

    It 'copies the linked file by default and names a link it cannot copy' {
        if (-not (New-Case 'off' 'false')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath 'target\alias').LinkType | Should -BeNullOrEmpty
        Get-Content -LiteralPath 'target\alias' | Should -Be 'hi'
        cmd /c mklink /D source\link real 2>&1 | Out-Null
        $output = (mise dot apply --yes 2>&1) -join "`n"
        $LASTEXITCODE | Should -Not -Be 0
        $output | Should -Match 'dotfiles.windows_symlinks'
    }
}
