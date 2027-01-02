Describe 'activate --completions' {
    # In a child process, because the functions that activation defines outlive it.
    It 'registers completions when <Shell> first asks for one' -TestCases @(
        @{ Shell = 'pwsh' }
        @{ Shell = 'powershell' }
    ) {
        param($Shell)
        $probe = @'
Set-StrictMode -Version Latest
$env:MISE_EXPERIMENTAL = '1'
$env:MISE_PWSH_CHPWD_WARNING = '0'
Remove-Item -ErrorAction Ignore Env:/AI_AGENT
mise activate pwsh --completions | Out-String | Invoke-Expression
Write-Output "before=$($Global:__mise_completions.Count)"
# how PSReadLine asks when someone presses Tab
$shell = [powershell]::Create('CurrentRunspace')
$result = [System.Management.Automation.CommandCompletion]::CompleteInput('mise activ', 10, $null, $shell)
Write-Output "complete=$($result.CompletionMatches.CompletionText)"
'@
        $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($probe))
        $out = & $Shell -NoProfile -NonInteractive -EncodedCommand $encoded 2>$null | Out-String

        $out | Should -Match 'before=0'
        $out | Should -Match 'complete=activate'
    }
}
