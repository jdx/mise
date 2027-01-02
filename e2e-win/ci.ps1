# Keep the console used to send Ctrl+C out of the rest of the suite. On
# Windows Start-Process opens a separate console unless given -NoNewWindow.
param(
    # Must end before the workflow step's own timeout, which ends the job without saying what
    # was still running. The suite takes about 15 minutes, or twice that with a full retry.
    [double]$TimeoutMinutes = 45
)
$ErrorActionPreference = 'Stop'
$deadline = (Get-Date).AddMinutes($TimeoutMinutes)
$started = (Get-Process -Id $PID).StartTime
$runner = Join-Path $PSScriptRoot 'run.ps1'
$work = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid()))
$stdout = Join-Path $work 'stdout.log'
$stderr = Join-Path $work 'stderr.log'

function Wait-Suite($Process) {
    $left = [math]::Max(0, ($deadline - (Get-Date)).TotalMilliseconds)
    return $Process.WaitForExit([int]$left)
}

# List what has started since this script did, including processes whose parent has exited.
# CPU time tells a busy loop from a process that waits.
function Show-Processes {
    # Comes first because it needs no WMI, which can itself be what hangs.
    Get-Process | Where-Object { $_.StartTime -ge $started } | Sort-Object StartTime |
        Format-Table Id, ProcessName, StartTime, @{ n = 'CPU(s)'; e = { [math]::Round($_.CPU, 1) } }, `
            @{ n = 'Threads'; e = { $_.Threads.Count } } |
        Out-String -Width 200 | Write-Host
    Get-CimInstance Win32_Process -OperationTimeoutSec 60 |
        Where-Object { $_.CreationDate -ge $started } | Sort-Object CreationDate |
        ForEach-Object { Write-Host "$($_.ProcessId) (parent $($_.ParentProcessId)): $($_.CommandLine)" }
}

try {
    $isolated = @{
        TEMP = $work.FullName
        TMP = $work.FullName
        MISE_DATA_DIR = Join-Path $work 'data'
        MISE_STATE_DIR = Join-Path $work 'state'
        MISE_CACHE_DIR = Join-Path $work 'cache'
        MISE_CONFIG_DIR = Join-Path $work 'config'
    }
    $worker = Start-Process pwsh -PassThru -WorkingDirectory $work -Environment $isolated `
        -ArgumentList "-NoProfile -File `"$runner`" -Group Timeout" `
        -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    $rest = Start-Process pwsh -PassThru -NoNewWindow `
        -ArgumentList "-NoProfile -File `"$runner`" -Group Rest"
    # Without an open handle, ExitCode is empty once the process is gone.
    $null = $worker.Handle, $rest.Handle

    $hung = @()
    if (!(Wait-Suite $rest)) { $hung += 'main suite' }
    if (!(Wait-Suite $worker)) { $hung += 'timeout suite' }
    if ($hung) {
        Write-Host "::error::Pester did not finish within $TimeoutMinutes minutes: $($hung -join ', ')"
        # Nothing in here may keep the job from ending as a failure.
        try { Show-Processes } catch { Write-Host "Could not list the processes: $_" }
    }
    Write-Host 'Output of the timeout suite:'
    Get-Content $stdout, $stderr
    if ($hung) { throw "Pester timed out ($($hung -join ', '))" }
    if ($rest.ExitCode -ne 0 -or $worker.ExitCode -ne 0) {
        throw "Pester failed (main suite $($rest.ExitCode), timeout suite $($worker.ExitCode))"
    }
} finally {
    foreach ($process in $rest, $worker) {
        if ($process -and !$process.HasExited) {
            $process.Kill($true)
            $null = $process.WaitForExit(10000)
        }
    }
    Remove-Item -LiteralPath $work -Recurse -Force
}
