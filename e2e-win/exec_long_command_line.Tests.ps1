Describe 'exec with a command line near the Windows limit' {
    # Windows refuses a command line over 32,767 characters, and `mise x` starts the tool with
    # its resolved path as the first word. A caller that fills the line cannot know how long that
    # path is: cargo hands a `rustc-wrapper` every argument and only switches to an `@argfile`
    # once the wrapper itself fails to start, so a line that started a mise shim was too long for
    # the tool behind it, and mise failed with os error 206. mise now starts the tool again under
    # the name it was asked for when Windows refuses the first line.

    BeforeAll {
        $script:OriginalDir = Get-Location
        $script:OriginalPath = $env:PATH
        Set-Location $TestDrive

        # A tool that reports what it was started with. Its directory is long, as an install
        # directory is next to the short name the tool is called by.
        $script:ToolDir = Join-Path $TestDrive ('install-' + ('n' * 110))
        New-Item -ItemType Directory -Path $script:ToolDir -Force | Out-Null
        $source = @'
using System;
static class LongArgs {
    static int Main(string[] args) {
        Console.Out.WriteLine("ARGV0:" + Environment.GetCommandLineArgs()[0]);
        Console.Out.WriteLine("COUNT:" + args.Length);
        Console.Out.WriteLine("LAST:" + (args.Length > 0 ? args[args.Length - 1] : ""));
        return 0;
    }
}
'@
        $sourceFile = Join-Path $TestDrive 'longargs.cs'
        $source | Out-File -FilePath $sourceFile -Encoding utf8NoBOM
        $script:Tool = Join-Path $script:ToolDir 'longargs.exe'
        # Windows PowerShell compiles it: pwsh cannot write a console application. Paths travel
        # through the environment so a TestDrive path cannot break the inner command string.
        $env:MISE_E2E_TOOL_SRC = $sourceFile
        $env:MISE_E2E_TOOL_OUT = $script:Tool
        powershell.exe -NoProfile -Command 'Add-Type -Path $env:MISE_E2E_TOOL_SRC -OutputAssembly $env:MISE_E2E_TOOL_OUT -OutputType ConsoleApplication'
        $script:CompileExit = $LASTEXITCODE
        Remove-Item Env:\MISE_E2E_TOOL_SRC, Env:\MISE_E2E_TOOL_OUT -ErrorAction SilentlyContinue

        $env:PATH = "$($script:ToolDir);$($script:OriginalPath)"
        $script:Mise = (Get-Command mise -CommandType Application | Select-Object -First 1).Source

        # .NET starts a process with the line `"<file>" <arguments>`. The longest line Windows
        # accepts is 32,766 characters. These arguments put the tool's own line, by its full
        # path, 10 characters past that.
        $script:Limit = 32766
        $total = $script:Limit + 10 - ('"' + $script:Tool + '" ').Length
        $word = 'w' * 99
        $count = [Math]::Floor($total / ($word.Length + 1)) - 1
        $script:Last = 'z' * ($total - $count * ($word.Length + 1))
        $script:Arguments = ((@($word) * $count) + $script:Last) -join ' '
        $script:ArgCount = $count + 1

        function script:Start-Line([string]$file, [string]$arguments) {
            $info = [System.Diagnostics.ProcessStartInfo]::new($file, $arguments)
            $info.UseShellExecute = $false
            $info.RedirectStandardOutput = $true
            $process = [System.Diagnostics.Process]::Start($info)
            $output = $process.StandardOutput.ReadToEnd()
            $process.WaitForExit()
            [pscustomobject]@{ ExitCode = $process.ExitCode; Output = $output }
        }
    }

    AfterAll {
        Set-Location $script:OriginalDir
        $env:PATH = $script:OriginalPath
        . "$PSScriptRoot\fixture-executables.ps1"
        Wait-MiseFixtureExecutables -Directory $TestDrive
    }

    It 'compiles the tool' {
        $script:CompileExit | Should -Be 0
    }

    It 'has a line that fits for mise and not for the tool by its full path' {
        # The premise. Without it the test below would pass on a mise that never retried.
        ('"' + $script:Mise + '" x -- longargs ' + $script:Arguments).Length |
            Should -BeLessOrEqual $script:Limit

        $nativeError = 0
        try {
            script:Start-Line $script:Tool $script:Arguments | Out-Null
        } catch {
            $nativeError = $_.Exception.GetBaseException().NativeErrorCode
        }
        $nativeError | Should -Be 206
    }

    It 'starts the tool with every argument' {
        $result = script:Start-Line $script:Mise ('x -- longargs ' + $script:Arguments)

        $result.ExitCode | Should -Be 0
        $result.Output | Should -Match "(?m)^COUNT:$($script:ArgCount)\r?$"
        $result.Output | Should -Match "(?m)^LAST:$($script:Last)\r?$"
        # What the tool gives up for it: its first word is the name it was asked for.
        $result.Output | Should -Match '(?m)^ARGV0:longargs\r?$'
    }

    It 'still starts the tool by its full path when the line fits' {
        $result = script:Start-Line $script:Mise 'x -- longargs one two'

        $result.ExitCode | Should -Be 0
        $result.Output | Should -Match '(?m)^COUNT:2\r?$'
        $result.Output | Should -Match ('(?m)^ARGV0:' + [regex]::Escape($script:Tool) + '\r?$')
    }
}
