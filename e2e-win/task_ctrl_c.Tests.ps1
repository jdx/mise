Describe 'task console interrupt' {
    BeforeAll {
        $script:OriginalDir = Get-Location
        Set-Location TestDrive:
        $script:OriginalTrusted = [Environment]::GetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', 'Process')
        $env:MISE_TRUSTED_CONFIG_PATHS = $TestDrive

        . "$PSScriptRoot\console-ctrl.ps1"
    }

    AfterAll {
        Set-Location $script:OriginalDir
        if ($null -eq $script:OriginalTrusted) {
            Remove-Item Env:MISE_TRUSTED_CONFIG_PATHS -ErrorAction Ignore
        } else {
            [Environment]::SetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', $script:OriginalTrusted, 'Process')
        }
    }

    It 'supervises the interrupt instead of leaving the task behind' {
        if (-not [MiseConsoleCtrl]::EnsureConsole()) {
            Set-ItResult -Skipped -Because 'the test host has no console to raise a control event on'
            return
        }

        @'
[tasks.sleeper]
# cmd.exe skips the current directory under NoDefaultCurrentDirectoryInExePath.
run = '.\sleeper.cmd'
'@ | Out-File -FilePath mise.toml -Encoding utf8NoBOM

        # A batch file, not a bare command: `cmd.exe` only stops to ask about terminating a
        # *batch job*, and that prompt is what left an orphan behind (discussion #13215).
        @'
@echo off
:loop
ping -n 2 127.0.0.1 >nul
goto loop
'@ | Out-File -FilePath sleeper.cmd -Encoding ascii

        $mise = (Get-Command mise).Source
        $log = Join-Path $TestDrive 'run.log'
        $descendants = @()
        $saved = @()
        $misePid = [MiseConsoleCtrl]::Start("`"$mise`" run sleeper", "$TestDrive", $log)
        try {
            (Wait-Until { (Get-Descendants $misePid).Count -gt 0 } 60) | Should -BeTrue -Because 'the task should start'
            $descendants = Get-Descendants $misePid
            $saved = @(Get-ProcessHandles $descendants)

            [MiseConsoleCtrl]::Interrupt($misePid)

            # The whole point of the fix: mise used to be torn down here by the default console
            # handler, leaving the `cmd.exe` waiting on its prompt holding the terminal.
            Start-Sleep -Seconds 3
            (Test-Running $misePid) | Should -BeTrue -Because 'mise should stay up to shut its task down'
            (Get-Content $log -Raw) | Should -BeLike '*press Ctrl-C again*'

            [MiseConsoleCtrl]::Interrupt($misePid)

            (Wait-Until { -not (Test-Running $misePid) } 60) | Should -BeTrue -Because 'a second interrupt should exit'
            [MiseConsoleCtrl]::ExitCode() | Should -Be 130 -Because 'an interrupt is distinguishable from a failure'
            foreach ($descendant in $descendants) {
                (Wait-Until { -not (Test-Running $descendant) } 30) |
                    Should -BeTrue -Because "the task process $descendant should not outlive mise"
            }
        } finally {
            if (Test-Running $misePid) {
                taskkill /F /T /PID $misePid 2>&1 | Out-Null
            }
            # The saved processes as well: once the parent is gone, a fresh walk from it finds
            # nothing. They are held by handle, so a reused PID cannot end an unrelated process.
            Stop-SavedProcesses $saved
            foreach ($descendant in (Get-Descendants $misePid)) {
                taskkill /F /PID $descendant 2>&1 | Out-Null
            }
            [MiseConsoleCtrl]::Release()
        }
    }
}
