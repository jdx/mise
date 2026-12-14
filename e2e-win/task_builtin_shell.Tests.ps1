Describe 'built-in task shell' {
    BeforeAll {
        $script:OriginalDir = Get-Location
        $script:OriginalPath = $env:PATH
        $script:OriginalTrusted = [Environment]::GetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', 'Process')
        $script:TestRoot = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Path $script:TestRoot | Out-Null
        $env:MISE_TRUSTED_CONFIG_PATHS = $script:TestRoot
        $script:OriginalExperimental = [Environment]::GetEnvironmentVariable('MISE_EXPERIMENTAL', 'Process')
        $env:MISE_EXPERIMENTAL = '1'
        # Take Git for Windows off PATH, so neither its bash nor its coreutils (`rm`, `cp`,
        # `mkdir`) can run the task: the built-in shell has to.
        $env:PATH = ($env:PATH -split ';' | Where-Object { $_ -notmatch '\\Git\\' }) -join ';'
        @'
[tasks.build]
shell = "mise"
run = "rm -rf dist && mkdir -p dist/sub && cp src/*.txt dist/sub && MSG=from-env mise run show"

[tasks.show]
shell = "mise"
run = "echo msg=$MSG"

[tasks.args]
shell = "mise"
run = "echo got"

[tasks.fails]
shell = "mise"
run = "false && echo not-run || exit 7"
'@ | Out-File -Encoding ascii (Join-Path $script:TestRoot 'mise.toml')
        Set-Location $script:TestRoot
        New-Item -ItemType Directory -Path src, dist | Out-Null
        'alpha' | Out-File -Encoding ascii src/a.txt
        'beta' | Out-File -Encoding ascii src/b.txt
        'stale' | Out-File -Encoding ascii dist/stale.txt
    }

    AfterAll {
        Set-Location $script:OriginalDir
        $env:PATH = $script:OriginalPath
        $env:MISE_TRUSTED_CONFIG_PATHS = $script:OriginalTrusted
        $env:MISE_EXPERIMENTAL = $script:OriginalExperimental
    }

    It 'runs a POSIX-style task with &&, an env assignment, a glob and built-in file commands' {
        $out = (mise run build 2>$null) -join "`n"
        $LASTEXITCODE | Should -Be 0
        # the command the shell started saw the assignment
        $out | Should -Match 'msg=from-env'
        # `rm -rf` removed the old file, `mkdir -p` made the nested directory, the glob matched both
        Test-Path dist/stale.txt | Should -BeFalse
        (Get-Content dist/sub/a.txt) | Should -Be 'alpha'
        (Get-Content dist/sub/b.txt) | Should -Be 'beta'
    }

    It 'appends arguments with POSIX quoting' {
        $out = (mise run --quiet args -- 'a  b' 'c' 2>$null) -join "`n"
        $out | Should -Be 'got a  b c'
    }

    It 'passes the exit code through' {
        mise run fails 2>$null | Out-Null
        $LASTEXITCODE | Should -Be 7
    }
}
