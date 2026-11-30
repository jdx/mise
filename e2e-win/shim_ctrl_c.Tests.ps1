Describe 'native shim console interrupt' {
    # Ctrl-C reaches every process on the console. A native shim that dies on it gives the shell
    # its prompt back while `mise x` and the tool are still running, and for a `.cmd` tool
    # `cmd.exe` then asks "Terminate batch job (Y/N)?" on a console the shell is also reading
    # (#16268). The shim has to stay up until its child decides what to do and exits.

    BeforeAll {
        $script:OriginalDir = Get-Location
        $script:OriginalPath = $env:PATH
        Set-Location TestDrive:

        . "$PSScriptRoot\console-ctrl.ps1"

        # A batch file, not a bare command: `cmd.exe` only asks about terminating a *batch job*,
        # and that prompt is what was left holding the console.
        @'
@echo off
:loop
ping -n 2 127.0.0.1 >nul
goto loop
'@ | Out-File -FilePath (Join-Path $TestDrive 'sleeper.cmd') -Encoding ascii

        # The shim sits in a directory that is not on PATH, so `mise x -- sleeper` finds
        # sleeper.cmd rather than this copy of the shim.
        $script:ShimDir = Join-Path $TestDrive 'shims'
        New-Item -ItemType Directory -Path $script:ShimDir -Force | Out-Null
        $script:Shim = Join-Path $script:ShimDir 'sleeper.exe'
        Copy-Item (Join-Path $PSScriptRoot '..\target\debug\mise-shim.exe') $script:Shim
        $env:PATH = "$TestDrive;$env:PATH"
    }

    AfterAll {
        Set-Location $script:OriginalDir
        $env:PATH = $script:OriginalPath

        . "$PSScriptRoot\fixture-executables.ps1"
        Wait-MiseFixtureExecutables -Directory $TestDrive
    }

    It 'waits for its child to handle the interrupt' {
        if (-not [MiseConsoleCtrl]::EnsureConsole()) {
            Set-ItResult -Skipped -Because 'the test host has no console to raise a control event on'
            return
        }

        $log = Join-Path $TestDrive 'shim.log'
        $descendants = @()
        $saved = @()
        $shimPid = [MiseConsoleCtrl]::Start("`"$script:Shim`"", "$TestDrive", $log)
        try {
            (Wait-Until { (Get-Descendants $shimPid).Count -ge 2 } 60) |
                Should -BeTrue -Because 'the shim should start `mise x` and the batch file'
            $descendants = Get-Descendants $shimPid
            $saved = @(Get-ProcessHandles $descendants)

            # Opened now, while both are running, so their exit times can still be read once they
            # are gone. Reading Handle is what makes .NET open the process handle.
            $miseX = Get-CimInstance Win32_Process -Filter "ParentProcessId = $shimPid" | Select-Object -First 1
            $shimProcess = Get-Process -Id $shimPid
            $childProcess = Get-Process -Id $miseX.ProcessId
            $null = $shimProcess.Handle, $childProcess.Handle

            [MiseConsoleCtrl]::Interrupt($shimPid)

            # The regression: the default console handler ended the shim here, while `cmd.exe`
            # was still waiting on its prompt.
            Start-Sleep -Seconds 3
            (Test-Running $shimPid) | Should -BeTrue -Because 'the shim should wait for its child'

            # The child got the interrupt too: answering its prompt ends the batch job, and only
            # then may the shim exit.
            [MiseConsoleCtrl]::Answer("Y`r`n")

            (Wait-Until { $shimProcess.HasExited -and $childProcess.HasExited } 60) |
                Should -BeTrue -Because "the shim and its child should exit. Output: $(Get-Content $log -Raw)"
            $childProcess.ExitTime | Should -Not -BeGreaterThan $shimProcess.ExitTime -Because 'the shim should outlive its child'
            foreach ($descendant in $descendants) {
                (Wait-Until { -not (Test-Running $descendant) } 30) |
                    Should -BeTrue -Because "process $descendant should not outlive the shim"
            }
        } finally {
            if (Test-Running $shimPid) {
                taskkill /F /T /PID $shimPid 2>&1 | Out-Null
            }
            # The saved processes as well: once the parent is gone, a fresh walk from it finds
            # nothing. They are held by handle, so a reused PID cannot end an unrelated process.
            Stop-SavedProcesses $saved
            foreach ($descendant in (Get-Descendants $shimPid)) {
                taskkill /F /PID $descendant 2>&1 | Out-Null
            }
            [MiseConsoleCtrl]::Release()
        }
    }
}
