Describe 'completion files' {
    It 'locates the script beside a PowerShell command without a native launcher' {
        $bin = Join-Path $TestDrive 'tool'
        New-Item -ItemType Directory -Path $bin -Force | Out-Null
        Set-Content (Join-Path $bin 'probe.ps1') 'throw "should not run"'
        Set-Content (Join-Path $bin '_probe.ps1') '# completion for probe'
        @'
[settings]
experimental = true

[tools]
node = "path:./tool"

[completions.probe.files]
powershell = "_probe.ps1"
'@ | Set-Content (Join-Path $TestDrive 'mise.toml')
        Push-Location $TestDrive
        try {
            mise trust | Out-Null
            mise completion powershell --tool probe | Should -Be '# completion for probe'
            $LASTEXITCODE | Should -Be 0
            mise completion powershell --tool node | Should -Be '# completion for probe'
            $LASTEXITCODE | Should -Be 0
        } finally {
            Pop-Location
        }
    }

    It 'lets a script load a file next to itself' {
        $bin = Join-Path $TestDrive "it's a tool"
        $share = Join-Path $bin 'share'
        New-Item -ItemType Directory -Path (Join-Path $bin 'bin'), $share -Force | Out-Null
        Set-Content (Join-Path $bin 'bin/nearprobe.cmd') '@exit /b 1'
        # Not named .ps1, so PowerShell could not dot-source it by its path.
        Set-Content (Join-Path $share 'nearprobe.completion') ". (Join-Path `$PSScriptRoot 'neighbor.ps1')"
        Set-Content (Join-Path $share 'neighbor.ps1') "Register-ArgumentCompleter -Native -CommandName nearprobe -ScriptBlock { 'from-neighbor' }"
        @'
[settings]
experimental = true

[tools]
node = "path:./it's a tool"

[completions.nearprobe.files]
powershell = "../share/nearprobe.completion"
'@ | Set-Content (Join-Path $TestDrive 'mise.toml')
        Push-Location $TestDrive
        try {
            mise trust | Out-Null
            mise hook-env --completions -s pwsh --force | Out-String | Invoke-Expression
            $line = 'nearprobe '
            # twice, as the loader is put back after each completion
            foreach ($i in 1, 2) {
                (TabExpansion2 $line $line.Length).CompletionMatches.CompletionText | Should -Be 'from-neighbor'
            }
            $env:__MISE_COMPLETION_LOADER | Should -BeNullOrEmpty
        } finally {
            if (Test-Path Function:__mise_clear_completions) { __mise_clear_completions }
            Pop-Location
        }
    }

    It 'keeps the existing generator when the tool name matches an interpreter script' {
        $bin = Join-Path $TestDrive 'generator'
        New-Item -ItemType Directory -Path $bin -Force | Out-Null
        Set-Content (Join-Path $bin 'node.ps1') 'throw "should not run"'
        Set-Content (Join-Path $bin 'other.cmd') '@echo generated-%1'
        @'
[settings]
experimental = true

[tools]
node = "path:./generator"

[completions]
other = "other fallback"
'@ | Set-Content (Join-Path $TestDrive 'mise.toml')
        Push-Location $TestDrive
        try {
            mise trust | Out-Null
            mise completion powershell --tool node | Should -Be 'generated-fallback'
            $LASTEXITCODE | Should -Be 0

            # Explicit declarations take priority, even when only their
            # generator can be launched directly.
            Add-Content mise.toml 'node = "other exact"'
            mise trust | Out-Null
            mise completion powershell --tool node | Should -Be 'generated-exact'
            $LASTEXITCODE | Should -Be 0
        } finally {
            Pop-Location
        }
    }
}
