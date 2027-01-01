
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

    # Note: Provider detection tests are skipped on Windows due to config discovery
    # complexities. The deps functionality is fully tested on Linux e2e tests.
    # See e2e/cli/test_deps for comprehensive coverage.
}
