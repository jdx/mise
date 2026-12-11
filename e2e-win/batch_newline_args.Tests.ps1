Describe 'a line break in an argument to a .cmd tool' {
    # https://github.com/jdx/mise/issues/16622: cmd.exe cannot receive one, so mise
    # says that instead of std's "batch file arguments are invalid".

    BeforeAll {
        $originalPath = Get-Location
        $originalTrustedConfigPaths = $env:MISE_TRUSTED_CONFIG_PATHS
        Set-Location TestDrive:
        $env:MISE_TRUSTED_CONFIG_PATHS = $TestDrive
        '@echo off', 'echo arg1=[%~1]' | Set-Content -Path showargs.cmd -Encoding ascii
    }

    AfterAll {
        Set-Location $originalPath
        if ($null -ne $originalTrustedConfigPaths) {
            $env:MISE_TRUSTED_CONFIG_PATHS = $originalTrustedConfigPaths
        } else {
            Remove-Item -Path Env:\MISE_TRUSTED_CONFIG_PATHS -ErrorAction SilentlyContinue
        }
    }

    It 'explains why mise exec cannot pass it' {
        $output = mise exec -- .\showargs.cmd "Line one`nLine two" 2>&1 | Out-String
        $LASTEXITCODE | Should -Not -Be 0
        $output | Should -Match 'argument 1 contains a line break'
        $output | Should -Not -Match 'batch file arguments are invalid'
    }

    It 'explains it for a task with a timeout, which another mise process starts' {
        @'
[tasks.timed]
file = "showargs.cmd"
timeout = "30s"
'@ | Set-Content -Path mise.toml -Encoding ascii

        $output = mise run timed "Line one`nLine two" 2>&1 | Out-String
        $LASTEXITCODE | Should -Not -Be 0
        $output | Should -Match 'argument 1 contains a line break'
        $output | Should -Not -Match 'batch file arguments are invalid'
    }

    It 'still passes a single-line argument' {
        $output = mise exec -- .\showargs.cmd "single line" | Select-Object -Last 1
        $LASTEXITCODE | Should -Be 0
        $output | Should -Be 'arg1=[single line]'
    }
}
