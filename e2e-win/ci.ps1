# Keep the console used to send Ctrl+C out of the rest of the suite. On
# Windows Start-Process opens a separate console unless given -NoNewWindow.
$ErrorActionPreference = 'Stop'
$runner = Join-Path $PSScriptRoot 'run.ps1'
$work = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid()))
$stdout = Join-Path $work 'stdout.log'
$stderr = Join-Path $work 'stderr.log'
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

    pwsh -NoProfile -File $runner -Group Rest
    $restExit = $LASTEXITCODE
    $worker.WaitForExit()
    Get-Content $stdout, $stderr
    if ($restExit -ne 0 -or $worker.ExitCode -ne 0) {
        throw "Pester failed (main suite $restExit, timeout suite $($worker.ExitCode))"
    }
} finally {
    if ($worker -and !$worker.HasExited) { $worker.Kill($true) }
    Remove-Item -LiteralPath $work -Recurse -Force
}
