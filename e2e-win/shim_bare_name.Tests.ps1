Describe 'native shim started by bare name' {
    # A `symlink` or `hardlink` shim is mise itself, and works out which shim it is from how it was
    # started. `CreateProcess` appends only `.exe` to a bare name and passes the name on unchanged,
    # as Node's `execFile` and Python's `subprocess` do. mise then looked the name up on PATH with
    # every PATHEXT extension, found the tool's own `.cmd` ahead of the shim (the order
    # `mise activate` gives), took that for the shim and refused to run it.

    BeforeAll {
        $script:OriginalDir = Get-Location
        $script:OriginalPath = $env:PATH
        $script:OriginalTrusted = [Environment]::GetEnvironmentVariable('MISE_TRUSTED_CONFIG_PATHS', 'Process')
        $script:OriginalShimMode = [Environment]::GetEnvironmentVariable('MISE_WINDOWS_SHIM_MODE', 'Process')

        $script:TestRoot = Join-Path $TestDrive 'bare-name'
        $script:ToolRoot = Join-Path $script:TestRoot 'faketool'
        New-Item -ItemType Directory -Path $script:ToolRoot -Force | Out-Null
        Set-Location $script:TestRoot
        $env:MISE_TRUSTED_CONFIG_PATHS = $script:TestRoot
        $env:MISE_WINDOWS_SHIM_MODE = 'symlink'

        "@echo off`r`necho REAL_TOOL" | Out-File -FilePath (Join-Path $script:ToolRoot 'barenametool.cmd') -Encoding ascii
        mise link --force node@e2e-barename $script:ToolRoot | Out-Null
        @'
[tools]
node = "e2e-barename"
'@ | Out-File -FilePath (Join-Path $script:TestRoot 'mise.toml') -Encoding ascii
        mise reshim --force | Out-Null

        # CI sets MISE_DATA_DIR to a `~` path. PowerShell expands that and CreateProcess does not,
        # so put the resolved directory on PATH.
        $script:ShimDir = (Resolve-Path (Join-Path $env:MISE_DATA_DIR 'shims')).ProviderPath
    }

    AfterAll {
        # First, so the `mise` below is not the copy the hardlink case put on PATH: reshim would
        # point the shims at it, and it goes away with TestDrive.
        $env:PATH = $script:OriginalPath
        # `Remove-Item` for an unset variable: `$null` would leave it present and empty.
        if ($null -ne $script:OriginalShimMode) {
            $env:MISE_WINDOWS_SHIM_MODE = $script:OriginalShimMode
        } else {
            Remove-Item Env:\MISE_WINDOWS_SHIM_MODE -ErrorAction SilentlyContinue
        }
        mise uninstall node@e2e-barename | Out-Null
        mise reshim --force | Out-Null
        Set-Location $script:OriginalDir
        if ($null -ne $script:OriginalTrusted) {
            $env:MISE_TRUSTED_CONFIG_PATHS = $script:OriginalTrusted
        } else {
            Remove-Item Env:\MISE_TRUSTED_CONFIG_PATHS -ErrorAction SilentlyContinue
        }
    }

    It 'runs the tool through a <Mode> shim when its own directory is ahead on PATH' -ForEach @(
        @{ Mode = 'symlink' }
        @{ Mode = 'hardlink' }
    ) {
        $shimDir = $script:ShimDir
        if ($Mode -eq 'hardlink') {
            # A hard link cannot cross volumes, so link to a copy of mise.exe beside the shim.
            $shimDir = Join-Path $TestDrive 'bare-name-hardlinks'
            New-Item -ItemType Directory -Path $shimDir -Force | Out-Null
            $mise = Join-Path $shimDir 'mise.exe'
            Copy-Item (Join-Path $PSScriptRoot '..\target\debug\mise.exe') $mise
            New-Item -ItemType HardLink -Path (Join-Path $shimDir 'barenametool.exe') -Target $mise |
                Out-Null
        } else {
            (Get-Item (Join-Path $shimDir 'barenametool.exe')).LinkType | Should -Be 'SymbolicLink'
        }
        $env:PATH = "$($script:ToolRoot);$shimDir;$($script:OriginalPath)"

        # PowerShell's own lookup would pick the `.cmd`, so start the process with the bare name.
        $psi = [System.Diagnostics.ProcessStartInfo]::new('barenametool')
        $psi.UseShellExecute = $false
        $psi.WorkingDirectory = $script:TestRoot
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $process = [System.Diagnostics.Process]::Start($psi)
        $stderr = $process.StandardError.ReadToEndAsync()
        $stdout = $process.StandardOutput.ReadToEnd()
        $process.WaitForExit()

        $process.ExitCode | Should -Be 0 -Because $stderr.Result
        $stdout.Trim() | Should -Be 'REAL_TOOL'
    }
}
