
Describe 'deps' {
    BeforeAll {
        $script:originalPath = Get-Location
        # Set experimental since deps requires it
        $env:MISE_EXPERIMENTAL = "1"
    }

    AfterAll {
        Set-Location $script:originalPath
        Remove-Item -Path Env:\MISE_TRUSTED_CONFIG_PATHS -ErrorAction SilentlyContinue
        Remove-Item -Path Env:\MISE_EXPERIMENTAL -ErrorAction SilentlyContinue
    }

    It 'lists no providers when no lockfiles exist' {
        # Create unique test directory to avoid config inheritance from repo root
        $testDir = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Path $testDir | Out-Null
        Set-Location $testDir
        $env:MISE_TRUSTED_CONFIG_PATHS = $testDir

        try {
            mise prepare --list | Should -Match 'No deps providers found'
        } finally {
            Set-Location $script:originalPath
            Remove-Item -Path $testDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }

    # Regression test for https://github.com/jdx/mise/discussions/8710.
    #
    # npm, pnpm and yarn are on PATH as a shebang script next to a .cmd file, with no
    # .exe. Command::new only appends .exe to a bare name, so the install used to fail
    # with "program not found".
    It 'runs <Tool> when it exists only as a .cmd file' -TestCases @(
        @{ Tool = 'npm'; Lockfile = 'package-lock.json' }
        @{ Tool = 'pnpm'; Lockfile = 'pnpm-lock.yaml' }
        @{ Tool = 'yarn'; Lockfile = 'yarn.lock' }
    ) {
        $testDir = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        $binDir = Join-Path $testDir 'bin'
        New-Item -ItemType Directory -Path $binDir | Out-Null
        $originalEnvPath = $env:PATH
        $miseDir = Split-Path (
            Get-Command -Type Application mise -All | Select-Object -First 1
        ).Source

        try {
            Set-Location $testDir
            $env:MISE_TRUSTED_CONFIG_PATHS = $testDir
            "[deps.$Tool]" | Out-File -FilePath 'mise.toml' -Encoding utf8NoBOM
            '{}' | Out-File -FilePath 'package.json' -Encoding utf8NoBOM
            New-Item -ItemType File -Path $Lockfile | Out-Null

            # The stub writes a file beside itself because a batch file's output is not
            # captured through the PowerShell pipeline on these runners (see
            # pipx.Tests.ps1).
            "#!/bin/sh`nexit 1" | Out-File -FilePath (Join-Path $binDir $Tool) -Encoding ascii
            @'
@echo off
> "%~dp0ran.txt" echo %*
exit /b 0
'@ | Out-File -FilePath (Join-Path $binDir "$Tool.cmd") -Encoding ascii

            # Only the stub can answer: the runner has its own npm, pnpm and yarn.
            $env:PATH = "$binDir;$miseDir;$env:SystemRoot\System32;$env:SystemRoot"
            $output = mise deps $Tool 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $output

            $marker = Join-Path $binDir 'ran.txt'
            $marker | Should -Exist
            (Get-Content -Path $marker -Raw).Trim() | Should -Be 'install'
        } finally {
            $env:PATH = $originalEnvPath
            Set-Location $script:originalPath
            Remove-Item -Path $testDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }

    # A wrapper runs `mise x -- yarn`, which must not check the auto provider again.
    It 'runs a <Mode>-mode command wrapper ahead of the tool it wraps' -ForEach @(
        @{ Mode = 'exe' }
        @{ Mode = 'file' }
    ) {
        $testDir = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        $binDir = Join-Path $testDir 'bin'
        New-Item -ItemType Directory -Path $binDir | Out-Null
        $originalEnvPath = $env:PATH
        $originalDataDir = [Environment]::GetEnvironmentVariable('MISE_DATA_DIR', 'Process')
        $originalShimMode = [Environment]::GetEnvironmentVariable('MISE_WINDOWS_SHIM_MODE', 'Process')

        try {
            Set-Location $testDir
            $env:MISE_TRUSTED_CONFIG_PATHS = $testDir
            $env:MISE_DATA_DIR = Join-Path $testDir 'data'
            $env:MISE_WINDOWS_SHIM_MODE = $Mode
            @'
[deps.yarn]
auto = true

[wrappers.yarn]
command = "wrapcmd"
'@ | Out-File -FilePath 'mise.toml' -Encoding utf8NoBOM
            '{}' | Out-File -FilePath 'package.json' -Encoding utf8NoBOM
            New-Item -ItemType File -Path 'yarn.lock' | Out-Null
            foreach ($name in @('yarn', 'wrapcmd')) {
                "@echo off`r`n> `"%~dp0$name.txt`" echo %*`r`nexit /b 0`r`n" |
                    Out-File -FilePath (Join-Path $binDir "$name.cmd") -Encoding ascii -NoNewline
            }

            $env:PATH = "$binDir;$originalEnvPath"
            mise reshim --force
            $LASTEXITCODE | Should -Be 0
            $extension = if ($Mode -eq 'file') { 'cmd' } else { 'exe' }
            Join-Path $env:MISE_DATA_DIR "command-wrappers\bin\yarn.$extension" | Should -Exist

            $output = mise deps yarn 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $output

            Join-Path $binDir 'yarn.txt' | Should -Not -Exist
            $marker = Join-Path $binDir 'wrapcmd.txt'
            $marker | Should -Exist
            (Get-Content -Path $marker -Raw).Trim() | Should -Be 'install'
        } finally {
            $env:PATH = $originalEnvPath
            foreach ($saved in @(
                @{ Name = 'MISE_DATA_DIR'; Value = $originalDataDir },
                @{ Name = 'MISE_WINDOWS_SHIM_MODE'; Value = $originalShimMode }
            )) {
                if ($null -eq $saved.Value) {
                    Remove-Item -Path "Env:\$($saved.Name)" -ErrorAction SilentlyContinue
                } else {
                    [Environment]::SetEnvironmentVariable($saved.Name, $saved.Value, 'Process')
                }
            }
            Set-Location $script:originalPath
            . "$PSScriptRoot\fixture-executables.ps1"
            Wait-MiseFixtureExecutables -Directory $testDir
            Remove-Item -Path $testDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }

    # Note: Provider detection tests are skipped on Windows due to config discovery
    # complexities. The deps functionality is fully tested on Linux e2e tests.
    # See e2e/cli/test_deps for comprehensive coverage.
}
