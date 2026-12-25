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
        # and this one leads to a directory only once the next has become a directory link
        cmd /c mklink /D source\chain link 2>&1 | Out-Null
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        # reading through a link of the wrong kind can work, so its kind is what tells
        foreach ($link in 'chain', 'link') {
            [System.IO.File]::GetAttributes((Join-Path (Get-Location) "target\$link")) -band [System.IO.FileAttributes]::Directory |
                Should -Be ([System.IO.FileAttributes]::Directory) -Because "$link leads to a directory"
        }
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

    It 'captures a directory with its links as they are' {
        if (-not (New-Case 'capture' 'true')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        cmd /c mklink /D source\link real 2>&1 | Out-Null
        # deployed as a file link, since it leads nowhere yet
        cmd /c mklink /D source\dangling missing 2>&1 | Out-Null
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        Set-Content -LiteralPath 'target\extra' -Value 'more'
        $target = (Join-Path (Get-Location) 'target') -replace '\\', '/'
        mise dot add --no-apply $target
        $LASTEXITCODE | Should -Be 0
        Get-Content -LiteralPath 'source\extra' | Should -Be 'more'
        (Get-Item -LiteralPath 'source\alias').LinkType | Should -Be 'SymbolicLink'
        (Get-Item -LiteralPath 'source\alias').Target | Should -Be 'tool'
        Get-Content -LiteralPath 'source\alias' | Should -Be 'hi'
        (Get-Item -LiteralPath 'source\link').LinkType | Should -Be 'SymbolicLink'
        (Get-Item -LiteralPath 'source\link').Target | Should -Be 'real'
        (Get-Item -LiteralPath 'source\dangling').Target | Should -Be 'missing'
        foreach ($link in 'link', 'dangling') {
            [System.IO.File]::GetAttributes((Join-Path (Get-Location) "source\$link")) -band [System.IO.FileAttributes]::Directory |
                Should -Be ([System.IO.FileAttributes]::Directory) -Because "$link is a directory link"
        }
    }

    It 'gives a link its kind once the directory it leads to appears' {
        if (-not (New-Case 'later' 'true')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        cmd /c mklink source\early later 2>&1 | Out-Null
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        mise dot status --missing
        $LASTEXITCODE | Should -Be 0
        New-Item -ItemType Directory -Path 'target\later' | Out-Null
        mise dot status --missing
        $LASTEXITCODE | Should -Not -Be 0
        # the link is a written path, so its reload command runs
        $root = (Get-Location).Path -replace '\\', '/'
        "[history.reload]`n`"$root/target/early`" = `"echo reloaded> $root/reloaded`"`n" |
            Out-File 'global.toml' -Encoding ascii
        $global = [Environment]::GetEnvironmentVariable('MISE_GLOBAL_CONFIG_FILE', 'Process')
        $env:MISE_GLOBAL_CONFIG_FILE = "$root/global.toml"
        mise dot apply --yes
        $applied = $LASTEXITCODE
        [Environment]::SetEnvironmentVariable('MISE_GLOBAL_CONFIG_FILE', $global, 'Process')
        $applied | Should -Be 0
        'reloaded' | Should -Exist
        [System.IO.File]::GetAttributes((Join-Path (Get-Location) 'target\early')) -band [System.IO.FileAttributes]::Directory |
            Should -Be ([System.IO.FileAttributes]::Directory)
        mise dot status --missing
        $LASTEXITCODE | Should -Be 0
    }

    It 'puts a directory in place of a recreated link for an entry beneath it' {
        if (-not (New-Case 'beneath' 'true')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        cmd /c mklink /D source\link real 2>&1 | Out-Null
        # outside dotfiles.root, where mise takes every file for a source
        $live = "$((Get-Location).Path)-live"
        $target = $live -replace '\\', '/'
        $config = "[settings.dotfiles]`nroot = `"{{ config_root }}`"`nwindows_symlinks = true`n`n[dotfile_groups.g]`nroot = `"source`"`ntarget = `"$target`"`nmode = `"copy`"`n"
        $config | Out-File mise.toml -Encoding ascii
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath "$live\link").LinkType | Should -Be 'SymbolicLink'
        cmd /c rmdir source\link 2>&1 | Out-Null
        "$config`n[dotfiles]`n`"$target/link/S.md`" = { content = `"mine`" }`n" | Out-File mise.toml -Encoding ascii
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath "$live\link").LinkType | Should -BeNullOrEmpty
        Get-Content -LiteralPath "$live\link\S.md" | Should -Be 'mine'
        Get-Content -LiteralPath "$live\real\S.md" | Should -Be 's'
    }

    It 'removes a directory link by <Name>' -ForEach @(
        @{ Name = 'unapply'; Declared = $true; Arguments = @('unapply', '--group', 'g', '--yes') }
        @{ Name = 'unapply once undeclared'; Declared = $false; Arguments = @('unapply', '--group', 'g', '--yes') }
        @{ Name = 'prune'; Declared = $false; Arguments = @('apply', '--prune', '--yes') }
    ) {
        if (-not (New-Case "group $Name" 'true')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        $root = (Get-Location).Path -replace '\\', '/'
        # the target lies outside dotfiles.root, where nothing is mise's to remove
        "[settings.dotfiles]`nwindows_symlinks = true`nroot = `"$root/source`"`n`n[dotfile_groups.g]`nroot = `".`"`ntarget = `"$root/target`"`nmode = `"copy`"`n" |
            Out-File 'mise.toml' -Encoding ascii
        cmd /c mklink /D source\link real 2>&1 | Out-Null
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath 'target\link').LinkType | Should -Be 'SymbolicLink'
        if (-not $Declared) {
            cmd /c rmdir source\link 2>&1 | Out-Null
        }
        mise dot @Arguments
        $LASTEXITCODE | Should -Be 0
        Test-Path -LiteralPath 'target\link' | Should -BeFalse
        Get-Content -LiteralPath 'source\real\S.md' | Should -Be 's'
    }

    It 'puts a file in place of a directory link it recreated' {
        if (-not (New-Case 'tofile' 'true')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        cmd /c mklink /D source\link real 2>&1 | Out-Null
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        cmd /c rmdir source\link 2>&1 | Out-Null
        Set-Content -LiteralPath 'source\link' -Value 'now'
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath 'target\link').LinkType | Should -BeNullOrEmpty
        Get-Content -LiteralPath 'target\link' | Should -Be 'now'
        Get-Content -LiteralPath 'target\real\S.md' | Should -Be 's'
    }

    It 'knows a recreated link when the config spells its directory in another case' {
        if (-not (New-Case 'respelled' 'true')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        cmd /c mklink /D source\link real 2>&1 | Out-Null
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        cmd /c rmdir source\link 2>&1 | Out-Null
        New-Item -ItemType Directory -Path 'source\link' | Out-Null
        Set-Content -LiteralPath 'source\link\S.md' -Value 'other'
        (Get-Content -LiteralPath 'mise.toml' -Raw) -creplace '/target"', '/TARGET"' |
            Out-File 'mise.toml' -Encoding ascii
        (mise dot apply --dry-run 2>&1) -join "`n" | Should -Match 'replace symlink .*link with a directory'
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath 'target\link').LinkType | Should -BeNullOrEmpty
        Get-Content -LiteralPath 'target\link\S.md' | Should -Be 'other'
        Get-Content -LiteralPath 'target\real\S.md' | Should -Be 's'
    }

    It 'puts a directory in place of a link an entry outside a group recreated' {
        if (-not (New-Case 'ungrouped' 'true')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        cmd /c mklink /D source\link real 2>&1 | Out-Null
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath 'target\link').LinkType | Should -Be 'SymbolicLink'
        cmd /c rmdir source\link 2>&1 | Out-Null
        New-Item -ItemType Directory -Path 'source\link' | Out-Null
        Set-Content -LiteralPath 'source\link\S.md' -Value 'other'
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath 'target\link').LinkType | Should -BeNullOrEmpty
        Get-Content -LiteralPath 'target\link\S.md' | Should -Be 'other'
        Get-Content -LiteralPath 'target\real\S.md' | Should -Be 's'
    }

    It 'captures a changed file over a stale link without dotfiles.windows_symlinks' {
        if (-not (New-Case 'add' 'false')) {
            Set-ItResult -Skipped -Because 'this runner cannot create symbolic links'
            return
        }
        $target = (Join-Path (Get-Location) 'target') -replace '\\', '/'
        "[settings.dotfiles]`nroot = `"{{ config_root }}`"`nwindows_symlinks = false`n`n[dotfile_groups.g]`nroot = `"source`"`ntarget = `"$target`"`nmode = `"copy`"`n" |
            Out-File mise.toml -Encoding ascii
        mise dot apply --yes
        $LASTEXITCODE | Should -Be 0
        # the copy of the link's own file holds nothing to capture
        mise dot add --force "$target/alias"
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath 'source\alias').LinkType | Should -Be 'SymbolicLink'

        cmd /c mklink source\stale nowhere 2>&1 | Out-Null
        Set-Content -LiteralPath 'target\stale' -Value 'mine'
        $output = (mise dot add --no-apply "$target/stale" 2>&1) -join "`n"
        $LASTEXITCODE | Should -Not -Be 0
        $output | Should -Match 'pass --force'
        mise dot add --force --no-apply "$target/stale"
        $LASTEXITCODE | Should -Be 0
        (Get-Item -LiteralPath 'source\stale').LinkType | Should -BeNullOrEmpty
        Get-Content -LiteralPath 'source\stale' | Should -Be 'mine'
    }
}
