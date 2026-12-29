Describe 'prune after an uninstall that failed because the tool was running' {
    BeforeAll {
        $script:originalPath = Get-Location
        $script:originalEnv = @{}
        foreach ($name in 'MISE_TRUSTED_CONFIG_PATHS', 'MISE_YES', 'MISE_DATA_DIR', 'MISE_STATE_DIR', 'MISE_CONFIG_FILE', 'MISE_INSTALLS_DIR', 'MISE_INSTALL_STORE_DIR', 'MISE_EXPERIMENTAL', 'MISE_INSTALL_LAYOUT') {
            $script:originalEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        }

        $script:testDir = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Path $script:testDir | Out-Null
        Set-Location $script:testDir
        $env:MISE_TRUSTED_CONFIG_PATHS = $script:testDir
        $env:MISE_YES = '1'
        $env:MISE_DATA_DIR = Join-Path $script:testDir 'data'
        # Its own state too: which other configs are tracked must not matter.
        $env:MISE_STATE_DIR = Join-Path $script:testDir 'state'
        $env:MISE_CONFIG_FILE = Join-Path $script:testDir 'mise.toml'
        $env:MISE_EXPERIMENTAL = '1'
        Remove-Item Env:\MISE_INSTALLS_DIR, Env:\MISE_INSTALL_STORE_DIR, Env:\MISE_INSTALL_LAYOUT -ErrorAction SilentlyContinue
        '' | Out-File -FilePath $env:MISE_CONFIG_FILE -Encoding utf8NoBOM

        mise install jq@1.8.1 | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "mise install jq failed with exit code $LASTEXITCODE"
        }
        $script:installDir = (mise where jq@1.8.1) | Select-Object -Last 1
        $script:toolDir = Join-Path $env:MISE_DATA_DIR 'installs\jq'
        # Another spelling of the tool, which links the same installation.
        $full = (mise tool jq --backend) | Select-Object -Last 1
        mise install "$full@1.8.1" | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "mise install $full failed with exit code $LASTEXITCODE"
        }
        if ((mise where "$full@1.8.1" | Select-Object -Last 1) -ne $script:installDir) {
            throw "$full does not share the installation of jq"
        }
        $script:otherDir = Join-Path $env:MISE_DATA_DIR "installs\$($full -replace '[:/]', '-')"
        if (-not (Test-Path -LiteralPath $script:otherDir)) {
            throw "no tool directory at $($script:otherDir)"
        }

        # jq blocks on stdin, so its file cannot be deleted until it is killed.
        $psi = [Diagnostics.ProcessStartInfo]::new((Join-Path $script:installDir 'jq.exe'), '.')
        $psi.RedirectStandardInput = $true
        $psi.UseShellExecute = $false
        $script:held = [Diagnostics.Process]::Start($psi)
        Start-Sleep -Milliseconds 300
    }

    AfterAll {
        if ($script:held -and -not $script:held.HasExited) {
            $script:held.Kill()
            $script:held.WaitForExit()
        }
        if ($script:held) { $script:held.Dispose() }
        if ($script:viaLink -and -not $script:viaLink.HasExited) {
            $script:viaLink.Kill()
            $script:viaLink.WaitForExit()
        }
        Set-Location $script:originalPath
        foreach ($name in $script:originalEnv.Keys) {
            if ($null -eq $script:originalEnv[$name]) {
                Remove-Item -Path "Env:\$name" -ErrorAction SilentlyContinue
            } else {
                [Environment]::SetEnvironmentVariable($name, $script:originalEnv[$name], 'Process')
            }
        }
    }

    It 'keeps what is left while the tool runs' {
        (Split-Path $script:installDir -Parent) | Should -Be (Join-Path $env:MISE_DATA_DIR 'i')
        & mise uninstall jq@1.8.1 2>&1 | Out-Null
        $LASTEXITCODE | Should -Not -Be 0
        Test-Path -LiteralPath $script:installDir | Should -BeTrue
        $marker = Get-ChildItem -Path $env:MISE_STATE_DIR -Recurse -File -Filter incomplete
        Get-Content -LiteralPath $marker.FullName | Should -Be (@($script:installDir) + (@('jq', (Split-Path $script:otherDir -Leaf)) | Sort-Object))

        $out = & mise prune 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $out
        $out | Should -Match 'is kept: still running as'
        Test-Path -LiteralPath $script:installDir | Should -BeTrue
    }

    It 'keeps it for a script that was started through a link of another spelling' {
        $script:held.Kill()
        $script:held.WaitForExit()
        New-Item -ItemType Directory -Path $script:otherDir -Force | Out-Null
        $link = Join-Path $script:otherDir 'through-link'
        New-Item -ItemType Junction -Path $link -Target $script:installDir | Out-Null
        'Start-Sleep -Seconds 120' | Out-File -FilePath (Join-Path $script:installDir 'loop.ps1') -Encoding utf8NoBOM
        $pwsh = (Get-Process -Id $PID).Path
        $loop = Join-Path $link 'loop.ps1'
        $script:viaLink = Start-Process -FilePath $pwsh -ArgumentList '-NoProfile', '-File', "`"$loop`"" -PassThru -WindowStyle Hidden
        Start-Sleep -Seconds 1
        $script:viaLink.HasExited | Should -BeFalse

        # The second time, the first may have removed the link.
        foreach ($attempt in 1, 2) {
            $out = & mise prune 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $out
            $out | Should -Match "is kept: still running as pid $($script:viaLink.Id) "
            Test-Path -LiteralPath $script:installDir | Should -BeTrue
        }
    }

    It 'deletes it and every link to it once the tool has exited' {
        $script:viaLink.Kill()
        $script:viaLink.WaitForExit()

        $out = & mise prune 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $out
        Test-Path -LiteralPath $script:installDir | Should -BeFalse -Because $out
        # Listed rather than tested one by one: a junction to nowhere fails Test-Path.
        $links = @(Get-ChildItem -LiteralPath $script:toolDir, $script:otherDir -Force -ErrorAction SilentlyContinue | Where-Object { $_.LinkType })
        $links.Count | Should -Be 0 -Because ($links.Name -join ', ')
    }
}
