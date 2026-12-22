Describe 'dotfiles-history-links' {
    BeforeAll {
        $script:OriginalDir = Get-Location
        $script:TestRoot = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Path $script:TestRoot | Out-Null
        # history tracks files under the home directory
        $script:Probe = Join-Path $HOME ("mise-history-links-" + [System.Guid]::NewGuid().ToString())

        # Saved here, restored in AfterAll: Pester runs every suite in one process.
        $script:Saved = @{}
        foreach ($name in 'MISE_CONFIG_DIR', 'MISE_STATE_DIR', 'MISE_EXPERIMENTAL') {
            $script:Saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        }

        # Whether this runner may create symbolic links (Developer Mode or elevation).
        $probeLink = Join-Path $script:TestRoot 'probe-link'
        try {
            New-Item -ItemType SymbolicLink -Path $probeLink -Target 'missing' -ErrorAction Stop | Out-Null
            $script:CanSymlink = $true
        } catch {
            $script:CanSymlink = $false
        }
        Remove-Item -LiteralPath $probeLink -Force -ErrorAction Ignore
    }

    AfterAll {
        Set-Location $script:OriginalDir
        Remove-Item -Path $script:TestRoot, $script:Probe -Recurse -Force -ErrorAction Ignore
        foreach ($name in $script:Saved.Keys) {
            if ($null -eq $script:Saved[$name]) {
                Remove-Item "Env:$name" -ErrorAction Ignore
            } else {
                [Environment]::SetEnvironmentVariable($name, $script:Saved[$name], 'Process')
            }
        }
    }

    It 'adopts relative file and directory links as symbolic links' {
        if (-not $script:CanSymlink) { Set-ItResult -Skipped -Because 'symlinks are not permitted'; return }
        $env:MISE_EXPERIMENTAL = '1'
        $probe = $script:Probe
        $origin = Join-Path $script:TestRoot 'origin.git'
        $originUrl = 'file:///' + $origin.Replace('\', '/')

        New-Item -ItemType Directory -Force -Path "$probe\agent\skills" | Out-Null
        Set-Content -LiteralPath "$probe\agent\AGENTS.md" -Value 'rules'
        Set-Content -LiteralPath "$probe\agent\skills\one.md" -Value 'skill'
        # the links sort before what they point at, so adoption writes them first
        New-Item -ItemType SymbolicLink -Path "$probe\a-file-link.md" -Target 'agent\AGENTS.md' | Out-Null
        New-Item -ItemType SymbolicLink -Path "$probe\a-dir-link" -Target 'agent\skills' | Out-Null
        git init --quiet --bare $origin

        # the current directory must not matter to where the links point
        Set-Location $script:TestRoot

        $env:MISE_CONFIG_DIR = Join-Path $script:TestRoot 'config-a'
        $env:MISE_STATE_DIR = Join-Path $script:TestRoot 'state-a'
        New-Item -ItemType Directory -Force -Path $env:MISE_CONFIG_DIR | Out-Null
        mise dot track "$probe\agent\AGENTS.md" "$probe\agent\skills\one.md" "$probe\a-file-link.md" "$probe\a-dir-link"
        mise dot origin set $originUrl
        mise dot sync

        # machine B: same config, fresh state, nothing on disk
        Remove-Item -LiteralPath "$probe\a-file-link.md", "$probe\a-dir-link" -Force
        Remove-Item -LiteralPath "$probe\agent" -Recurse -Force
        $configA = Join-Path $env:MISE_CONFIG_DIR 'config.toml'
        $env:MISE_CONFIG_DIR = Join-Path $script:TestRoot 'config-b'
        $env:MISE_STATE_DIR = Join-Path $script:TestRoot 'state-b'
        New-Item -ItemType Directory -Force -Path $env:MISE_CONFIG_DIR | Out-Null
        Copy-Item -LiteralPath $configA -Destination $env:MISE_CONFIG_DIR
        mise bootstrap --adopt $originUrl --only dotfiles --yes
        $LASTEXITCODE | Should -Be 0

        $file = Get-Item -LiteralPath "$probe\a-file-link.md" -Force
        $file.LinkType | Should -Be 'SymbolicLink'
        $file.Target | Should -Be 'agent\AGENTS.md'
        Get-Content -LiteralPath $file.FullName | Should -Be 'rules'

        $dir = Get-Item -LiteralPath "$probe\a-dir-link" -Force
        $dir.LinkType | Should -Be 'SymbolicLink'
        $dir.Target | Should -Be 'agent\skills'
        Get-Content -LiteralPath "$probe\a-dir-link\one.md" | Should -Be 'skill'
    }
}
