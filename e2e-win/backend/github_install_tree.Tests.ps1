Describe 'install tree digests on Windows' {
    # verify_installs records in mise.lock a digest of each installed tool's files. A Windows
    # target's digest leaves out execute bits and counts a link as the file it names, so an
    # install here, which copies the .mise-bins entry that other hosts link, records the same
    # digest that `mise lock` computes for windows-x64 on Linux.
    # e2e/lockfile/test_lockfile_verify_installs asserts this same value there.
    BeforeAll {
        $originalLocation = Get-Location
        $saved = @{}
        foreach ($name in @(
            'MISE_DATA_DIR', 'MISE_CONFIG_FILE', 'MISE_TRUSTED_CONFIG_PATHS', 'MISE_EXPERIMENTAL',
            'MISE_LOCKFILE', 'MISE_VERIFY_INSTALLS', 'MISE_LOCKFILE_MODE', 'MISE_USE_VERSIONS_HOST'
        )) {
            $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        }

        Set-Location TestDrive:
        $env:MISE_DATA_DIR = Join-Path $TestDrive 'data'
        $env:MISE_CONFIG_FILE = Join-Path $TestDrive 'mise.toml'
        $env:MISE_TRUSTED_CONFIG_PATHS = $TestDrive
        $env:MISE_EXPERIMENTAL = '1'
        $env:MISE_LOCKFILE = '1'
        $env:MISE_VERIFY_INSTALLS = '1'
        $env:MISE_LOCKFILE_MODE = 'generate'
        # A digest from mise-versions' lists is not counted as verified until an install confirms it.
        $env:MISE_USE_VERSIONS_HOST = '0'

        @'
[tools."github:jdx/mise-test-fixtures"]
version = "1.0.0"
asset_pattern = "hello-world-1.0.0.tar.gz"
bin_path = "hello-world-1.0.0/bin"
filter_bins = "hello-world"
'@ | Out-File -FilePath $env:MISE_CONFIG_FILE -Encoding utf8NoBOM
        $lockfile = Join-Path $TestDrive 'mise.lock'
        New-Item -ItemType File -Path $lockfile -Force | Out-Null

        $expected = 'tree = "windows-v1-sha256:7a3a493f4682f91b4e4106f89c81f6a3be3ccce0fe386925c96fb79d93a3a1dd;options=ced97e14f7168607"'
        function Get-Trees {
            @(Get-Content -LiteralPath $lockfile | Where-Object { $_ -match '^tree = ' } | Sort-Object -Unique)
        }
    }

    AfterAll {
        Set-Location $originalLocation
        foreach ($name in $saved.Keys) {
            if ($null -eq $saved[$name]) {
                Remove-Item -Path "Env:\$name" -ErrorAction SilentlyContinue
            } else {
                [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')
            }
        }
    }

    It 'records the digest Linux computes for windows-x64, and none for other platforms' {
        mise install
        $LASTEXITCODE | Should -Be 0
        $trees = @(Get-Trees)
        $trees.Count | Should -Be 1
        $trees[0] | Should -Be $expected
    }

    It 'finds the install matches on the next run' {
        $output = mise install 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $output | Should -Match '1 installed tool matches mise\.lock'
    }

    It 'reinstalls a tool whose .mise-bins copy changed' {
        $installDir = (mise where github:jdx/mise-test-fixtures | Select-Object -Last 1).Trim() -replace '/', '\'
        $entry = Join-Path $installDir '.mise-bins\hello-world'
        Test-Path $entry -PathType Leaf | Should -BeTrue
        Add-Content -LiteralPath $entry -Value 'echo pwned'

        $output = mise install 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0
        $output | Should -Match 'the installed files differ from mise\.lock'
        Get-Content -LiteralPath $entry -Raw | Should -Not -Match 'pwned'
        (mise install 2>&1 | Out-String) | Should -Match '1 installed tool matches mise\.lock'
    }

    It 'computes the same digest in mise lock' {
        $kept = Get-Content -LiteralPath $lockfile | Where-Object { $_ -notmatch '^tree = ' }
        Set-Content -LiteralPath $lockfile -Value $kept
        @(Get-Trees).Count | Should -Be 0

        $env:MISE_DEBUG = '1'
        try {
            $output = mise lock 2>&1 | Out-String
        } finally {
            Remove-Item Env:\MISE_DEBUG -ErrorAction SilentlyContinue
        }
        $LASTEXITCODE | Should -Be 0
        $trees = @(Get-Trees)
        $lines = ($output -split "`r?`n" | Where-Object { $_ -notmatch '^DEBUG (GET|HEAD) ' } | Select-Object -First 80) -join "`n"
        $trees.Count | Should -Be 1 -Because "mise lock printed:`n$lines`nand wrote:`n$(Get-Content -LiteralPath $lockfile -Raw)"
        $trees[0] | Should -Be $expected
    }
}
