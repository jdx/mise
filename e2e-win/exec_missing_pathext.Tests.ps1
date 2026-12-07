Describe 'exec_missing_pathext' {
    # Regression test for #16580: an editor started an MCP server through the `npx` shim with no
    # PATHEXT in its environment. A bare `npx` then matched no file, not even node's `npx.cmd`, and
    # the shim said no version was set for it. mise now fills in Windows' default PATHEXT.

    BeforeAll {
        $script:miseExe = (Get-Command mise).Source

        $script:workdir = Join-Path -Path $TestDrive -ChildPath 'project'
        $bin = Join-Path -Path $script:workdir -ChildPath 'bin'
        New-Item -ItemType Directory -Force -Path $bin | Out-Null
        Set-Content -Path (Join-Path -Path $bin -ChildPath 'pathext-16580.cmd') -Value "@echo off`r`necho found-%PATHEXT%"
        Set-Content -Path (Join-Path -Path $script:workdir -ChildPath 'mise.toml') -Value "[env]`n_.path = ['bin']"
        Push-Location $script:workdir
        mise trust | Out-Null

        $script:savedPathext = $env:PATHEXT
    }

    AfterEach {
        $env:PATHEXT = $script:savedPathext
    }

    AfterAll {
        Pop-Location
    }

    It 'finds a .cmd by its bare name when PATHEXT is unset' {
        Remove-Item -Path Env:PATHEXT -ErrorAction Ignore
        $out = (& $script:miseExe exec -- pathext-16580 2>&1 | Out-String)
        $LASTEXITCODE | Should -Be 0
        # The command also gets the default, for the lookups it makes itself.
        $out | Should -Match 'found-\.COM;\.EXE;\.BAT;\.CMD'
    }

    It 'finds a .cmd by its bare name when PATHEXT lists no extension' {
        # PowerShell removes a variable assigned an empty string, so this is the closest it gets
        # to an empty PATHEXT.
        $env:PATHEXT = ';'
        $out = (& $script:miseExe exec -- pathext-16580 2>&1 | Out-String)
        $LASTEXITCODE | Should -Be 0
        $out | Should -Match 'found-\.COM;\.EXE;\.BAT;\.CMD'
    }

    It 'keeps a PATHEXT the user set' {
        $env:PATHEXT = '.EXE;.CMD'
        $out = (& $script:miseExe exec -- pathext-16580 2>&1 | Out-String)
        $LASTEXITCODE | Should -Be 0
        $out | Should -Match 'found-\.EXE;\.CMD'
    }
}
