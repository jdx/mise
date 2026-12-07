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

        # PATHEXT is set only for mise: PowerShell reads it too, and with no extension in it,
        # refuses to start mise.exe at all. This also gives mise a truly empty value, which
        # PowerShell's own environment cannot hold. `$Pathext` is untyped, as `[string]` turns
        # `$null` into an empty string.
        function script:Invoke-MiseWithPathext($Pathext) {
            $psi = [System.Diagnostics.ProcessStartInfo]::new($script:miseExe)
            foreach ($arg in 'exec', '--', 'pathext-16580') {
                $psi.ArgumentList.Add($arg)
            }
            $psi.WorkingDirectory = $script:workdir
            $psi.UseShellExecute = $false
            $psi.RedirectStandardOutput = $true
            $psi.RedirectStandardError = $true
            if ($null -eq $Pathext) {
                $psi.Environment.Remove('PATHEXT') | Out-Null
            } else {
                $psi.Environment['PATHEXT'] = $Pathext
            }
            $process = [System.Diagnostics.Process]::Start($psi)
            $stderr = $process.StandardError.ReadToEndAsync()
            $stdout = $process.StandardOutput.ReadToEnd()
            $process.WaitForExit()
            [pscustomobject]@{ ExitCode = $process.ExitCode; Output = $stdout + $stderr.Result }
        }
    }

    AfterAll {
        Pop-Location
    }

    It 'finds a .cmd by its bare name when PATHEXT is <Case>' -TestCases @(
        @{ Case = 'unset'; Pathext = $null },
        @{ Case = 'empty'; Pathext = '' },
        @{ Case = 'only separators'; Pathext = ';' }
    ) {
        param($Case, $Pathext)
        $result = Invoke-MiseWithPathext $Pathext
        $result.Output | Should -Match 'found-'
        $result.ExitCode | Should -Be 0
        # The command also gets the default, for the lookups it makes itself.
        $result.Output | Should -Match 'found-\.COM;\.EXE;\.BAT;\.CMD'
    }

    It 'keeps a PATHEXT the user set' {
        $result = Invoke-MiseWithPathext '.EXE;.CMD'
        $result.ExitCode | Should -Be 0
        $result.Output | Should -Match 'found-\.EXE;\.CMD\s*$'
    }
}
