param(
    [string]$TestName,
    [ValidateSet('All', 'Timeout', 'Rest')]
    [string]$Group = 'All',
    [string]$RetryFrom
)

$config = New-PesterConfiguration
$config.Run.Path = $PSScriptRoot
$config.Run.Exit = ($Group -eq 'All')
$config.Run.PassThru = ($Group -ne 'All')
$config.TestResult.Enabled = $true
if ($Group -ne 'All') {
    # Names each file and block as it starts, so the log of a hung job shows where it stopped.
    $config.Output.Verbosity = 'Detailed'
}

$timeoutFile = Join-Path $PSScriptRoot 'task_timeout_ctrl_c.Tests.ps1'
if ($Group -eq 'Timeout') {
    $config.Run.Path = $timeoutFile
} elseif ($Group -eq 'Rest') {
    $config.Run.ExcludePath = $timeoutFile
}

if ($TestName) {
    $config.Filter.FullName = $TestName
}

$env:PATH = "$PSScriptRoot\..\target\debug;$env:PATH"

if ($Group -eq 'All') {
    Invoke-Pester -Configuration $config
    return
}

# Keep the first report and start the retry in a fresh PowerShell process.
# Run whole files so Pester repeats their discovery and setup hooks.
if ($RetryFrom) {
    $retry = Import-Clixml -LiteralPath $RetryFrom -ErrorAction Stop
    $config.Run.Path = [string[]]$retry.Files
    $config.TestResult.OutputPath = 'TestResults.retry.xml'
}

function Get-TestKey($Test) {
    "$($Test.ScriptBlock.File):$($Test.StartLine):$($Test.ExpandedPath)"
}

$result = Invoke-Pester -Configuration $config
# A missing console would silently skip the Ctrl+C assertions.
if ($Group -eq 'Timeout' -and $result.SkippedCount) {
    throw 'The timeout suite must pass without skips in its private console'
}

# Discovery and setup failures can leave an incomplete list of tests.
if (!$RetryFrom -and $result.FailedCount -gt 0 -and
    !$result.FailedBlocksCount -and !$result.FailedContainersCount) {
    $files = @($result.Containers | Where-Object FailedCount -GT 0 | ForEach-Object { $_.Item.FullName })
    $failed = @($result.Failed | ForEach-Object { Get-TestKey $_ })
    if (!$files.Count -or $failed.Count -ne $result.FailedCount) {
        throw 'Unable to identify failed Pester tests'
    }
    # Parameterized cases can have identical names and locations. A passing
    # sibling must not stand in for a missing failure on the second run.
    foreach ($test in $result.Passed) {
        $key = Get-TestKey $test
        if ($failed -ccontains $key) { $failed += $key }
    }
    $manifest = New-TemporaryFile -ErrorAction Stop
    try {
        @{ Files = $files; Failed = $failed } | Export-Clixml -LiteralPath $manifest -ErrorAction Stop
        Write-Warning "Retrying failed Pester files in 30 seconds: $($files -join ', ')"
        Start-Sleep -Seconds 30
        pwsh -NoProfile -File $PSCommandPath -Group $Group -RetryFrom $manifest.FullName
        exit $LASTEXITCODE
    } finally {
        Remove-Item -LiteralPath $manifest -Force
    }
}

if ($result.Result -ne 'Passed' -or !$result.PassedCount) {
    throw "Pester group $Group failed or ran no passing tests"
}
if ($RetryFrom) {
    # Each passing case can satisfy only one original occurrence.
    $passed = [Collections.Generic.List[string]]::new()
    foreach ($test in $result.Passed) { $passed.Add((Get-TestKey $test)) }
    foreach ($key in $retry.Failed) {
        if (!$passed.Remove($key)) { throw "Previously failed test did not pass: $key" }
    }
}
