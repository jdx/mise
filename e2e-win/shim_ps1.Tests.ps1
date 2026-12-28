Describe 'shims for PowerShell scripts' {
    # Regression test for #17663: gsudo ships `Invoke-gsudo.ps1` beside its .exe. mise made a shim
    # for it that handed the script straight to Windows, which cannot start one.

    BeforeAll {
        $script:OriginalDir = Get-Location
        $script:OriginalPath = $env:PATH
        $script:OriginalTrusted = $env:MISE_TRUSTED_CONFIG_PATHS
        $script:OriginalShimMode = $env:MISE_WINDOWS_SHIM_MODE

        $script:TestRoot = Join-Path $TestDrive 'shim-ps1'
        # A space in the path, which the script's path carries onto PowerShell's command line.
        $script:ToolRoot = Join-Path $script:TestRoot 'fake tool'
        New-Item -ItemType Directory -Path $script:ToolRoot -Force | Out-Null
        Set-Location $script:TestRoot
        $env:MISE_TRUSTED_CONFIG_PATHS = $script:TestRoot

        @'
"HOST:$($PSVersionTable.PSEdition)"
foreach ($arg in $args) { "ARG:$arg" }
exit 7
'@ | Out-File -FilePath (Join-Path $script:ToolRoot 'Invoke-Ps1Shim.ps1') -Encoding ascii
        'WScript.Echo "VBS:" & WScript.Arguments(0)' |
            Out-File -FilePath (Join-Path $script:ToolRoot 'vbsshim.vbs') -Encoding ascii
        # A program and a script of one name: the program is the command, as in node's npm.
        "@echo off`r`necho BOTH:cmd" | Out-File -FilePath (Join-Path $script:ToolRoot 'bothshim.cmd') -Encoding ascii
        '"BOTH:ps1"' | Out-File -FilePath (Join-Path $script:ToolRoot 'bothshim.ps1') -Encoding ascii

        # A program of the same name that the user has elsewhere on PATH.
        $script:OtherDir = Join-Path $script:TestRoot 'other'
        New-Item -ItemType Directory -Path $script:OtherDir -Force | Out-Null
        '"LATER:tool"' | Out-File -FilePath (Join-Path $script:ToolRoot 'latershim.ps1') -Encoding ascii
        "@echo off`r`necho LATER:other" | Out-File -FilePath (Join-Path $script:OtherDir 'latershim.cmd') -Encoding ascii

        '"DOTTED:$args"' | Out-File -FilePath (Join-Path $script:ToolRoot 'dotted.ps1shim.ps1') -Encoding ascii

        # Core node's Windows bin path is the install root. Nothing is downloaded.
        mise link --force node@e2e-shimps1 $script:ToolRoot | Out-Null
        "[tools]`nnode = `"e2e-shimps1`"" | Out-File -FilePath (Join-Path $script:TestRoot 'mise.toml') -Encoding ascii

        $script:ShimDir = (Resolve-Path (Join-Path $env:MISE_DATA_DIR 'shims')).Path
    }

    AfterAll {
        if ($null -ne $script:OriginalShimMode) {
            $env:MISE_WINDOWS_SHIM_MODE = $script:OriginalShimMode
        } else {
            Remove-Item Env:\MISE_WINDOWS_SHIM_MODE -ErrorAction SilentlyContinue
        }
        mise uninstall node@e2e-shimps1 | Out-Null
        mise reshim --force | Out-Null
        Set-Location $script:OriginalDir
        $env:PATH = $script:OriginalPath
        if ($null -ne $script:OriginalTrusted) {
            $env:MISE_TRUSTED_CONFIG_PATHS = $script:OriginalTrusted
        } else {
            Remove-Item Env:\MISE_TRUSTED_CONFIG_PATHS -ErrorAction SilentlyContinue
        }
    }

    Context '<Mode> mode' -ForEach @(
        @{ Mode = 'exe'; Ext = 'exe' },
        @{ Mode = 'symlink'; Ext = 'exe' },
        @{ Mode = 'file'; Ext = 'cmd' }
    ) {
        BeforeAll {
            $env:MISE_WINDOWS_SHIM_MODE = $Mode
            mise reshim --force | Out-Null
            $script:Shim = Join-Path $script:ShimDir "invoke-ps1shim.$Ext"
        }

        It 'runs a .ps1 with its arguments and exit code' {
            $out = & $script:Shim 'a b' '-Flag' 2>&1 | ForEach-Object { "$_" }
            $LASTEXITCODE | Should -Be 7
            $out | Should -Contain 'HOST:Core'
            $out | Should -Contain 'ARG:a b'
            $out | Should -Contain 'ARG:-Flag'
        }

        It 'runs a .vbs' {
            $out = & (Join-Path $script:ShimDir "vbsshim.$Ext") hello 2>&1 | ForEach-Object { "$_" }
            $LASTEXITCODE | Should -Be 0
            $out | Should -Be 'VBS:hello'
        }

        It 'still prefers a program to a script of the same name' {
            $out = & (Join-Path $script:ShimDir "bothshim.$Ext") 2>&1 | ForEach-Object { "$_" }
            $LASTEXITCODE | Should -Be 0
            $out | Should -Be 'BOTH:cmd'
        }

        It 'runs the tool script ahead of a program elsewhere on PATH' {
            $env:PATH = "$($script:OtherDir);$($script:OriginalPath)"
            try {
                $out = & (Join-Path $script:ShimDir "latershim.$Ext") 2>&1 | ForEach-Object { "$_" }
            } finally {
                $env:PATH = $script:OriginalPath
            }
            $LASTEXITCODE | Should -Be 0
            $out | Should -Be 'LATER:tool'
        }
    }

    It 'runs a script by its bare name or file name through mise x' {
        foreach ($name in 'invoke-ps1shim', 'Invoke-Ps1Shim.ps1') {
            $out = mise x -- $name one 2>&1 | ForEach-Object { "$_" }
            $LASTEXITCODE | Should -Be 7
            $out | Should -Contain 'ARG:one'
        }
        mise x -- dotted.ps1shim one | Should -Be 'DOTTED:one'
    }

    It 'says which interpreter is missing' {
        $mise = (Get-Command mise).Source
        # cscript stays reachable to Windows itself in System32, and mise must not start it from
        # there when PATH does not have it.
        $env:PATH = $script:OtherDir
        try {
            $ps1 = & $mise x -- invoke-ps1shim 2>&1 | Out-String
            $ps1Exit = $LASTEXITCODE
            $vbs = & $mise x -- vbsshim hello 2>&1 | Out-String
            $vbsExit = $LASTEXITCODE
        } finally {
            $env:PATH = $script:OriginalPath
        }
        $ps1Exit | Should -Not -Be 0
        $vbsExit | Should -Not -Be 0
        $ps1 | Should -Match 'pwsh or powershell not found on PATH'
        $vbs | Should -Match 'cscript not found on PATH'
        $vbs | Should -Not -Match 'VBS:hello'
    }

    It 'uses Windows PowerShell when pwsh is not on PATH' {
        $mise = (Get-Command mise).Source
        $system = [Environment]::SystemDirectory
        $env:PATH = "$system;$system\WindowsPowerShell\v1.0"
        # Its default policy refuses every script, and the policy is not what is tested here.
        $originalPolicy = $env:PSExecutionPolicyPreference
        $env:PSExecutionPolicyPreference = 'Bypass'
        try {
            $out = & $mise x -- invoke-ps1shim one 2>&1 | ForEach-Object { "$_" }
            $LASTEXITCODE | Should -Be 7
            $out | Should -Contain 'HOST:Desktop'
            $out | Should -Contain 'ARG:one'
        } finally {
            $env:PATH = $script:OriginalPath
            if ($null -ne $originalPolicy) {
                $env:PSExecutionPolicyPreference = $originalPolicy
            } else {
                Remove-Item Env:\PSExecutionPolicyPreference -ErrorAction SilentlyContinue
            }
        }
    }

    It 'still says when a command does not exist' {
        $out = mise x -- no-such-ps1shim 2>&1 | Out-String
        $LASTEXITCODE | Should -Not -Be 0
        $out | Should -Match 'cannot find binary path'
    }
}
