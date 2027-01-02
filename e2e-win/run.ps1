param(
    [string]$TestName,
    [ValidateSet('All', 'Timeout', 'Rest')]
    [string]$Group = 'All'
)

$config = New-PesterConfiguration
$config.Run.Path = $PSScriptRoot
$config.Run.Exit = ($Group -eq 'All')
$config.Run.PassThru = ($Group -ne 'All')
$config.TestResult.Enabled = $true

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
} else {
    $result = Invoke-Pester -Configuration $config
    if ($result.Result -ne 'Passed' -or !$result.PassedCount) {
        throw "Pester group $Group failed or ran no passing tests"
    }
    # A missing console would silently skip the Ctrl+C assertions.
    if ($Group -eq 'Timeout' -and $result.SkippedCount) {
        throw 'The timeout suite must pass without skips in its private console'
    }
}
