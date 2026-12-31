Describe 'prune after a tool moved to another backend' {
    # https://github.com/jdx/mise/issues/17947: the installation of the previous backend is in
    # the short store with no version link to it, so no tool lists it.
    BeforeAll {
        $script:originalPath = Get-Location
        $script:originalEnv = @{}
        foreach ($name in 'MISE_TRUSTED_CONFIG_PATHS', 'MISE_YES', 'MISE_DATA_DIR', 'MISE_STATE_DIR', 'MISE_CONFIG_FILE', 'MISE_INSTALLS_DIR', 'MISE_INSTALL_STORE_DIR', 'MISE_EXPERIMENTAL', 'MISE_INSTALL_LAYOUT') {
            $script:originalEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        }

        $script:testDir = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Path $script:testDir | Out-Null
        Set-Location $script:testDir
        $env:MISE_TRUSTED_CONFIG_PATHS = $script:testDir
        $env:MISE_YES = '1'
        $env:MISE_DATA_DIR = Join-Path $script:testDir 'data'
        # Its own state too: which other configs are tracked must not matter.
        $env:MISE_STATE_DIR = Join-Path $script:testDir 'state'
        $env:MISE_CONFIG_FILE = Join-Path $script:testDir 'mise.toml'
        $env:MISE_EXPERIMENTAL = '1'
        Remove-Item Env:\MISE_INSTALLS_DIR, Env:\MISE_INSTALL_STORE_DIR, Env:\MISE_INSTALL_LAYOUT -ErrorAction SilentlyContinue

        foreach ($plugin in 'one', 'two') {
            $dir = Join-Path $env:MISE_DATA_DIR "plugins\$plugin"
            New-Item -ItemType Directory -Path "$dir\hooks" -Force | Out-Null
            "PLUGIN = { name = `"$plugin`", version = `"1.0.0`" }" | Out-File -FilePath "$dir\metadata.lua" -Encoding utf8NoBOM
            'function PLUGIN:BackendListVersions(ctx) return { versions = { "1.0.0" } } end' | Out-File -FilePath "$dir\hooks\backend_list_versions.lua" -Encoding utf8NoBOM
            'function PLUGIN:BackendInstall(ctx) return {} end' | Out-File -FilePath "$dir\hooks\backend_install.lua" -Encoding utf8NoBOM
            'function PLUGIN:BackendExecEnv(ctx) return { env_vars = {} } end' | Out-File -FilePath "$dir\hooks\backend_exec_env.lua" -Encoding utf8NoBOM
        }

        $script:dirs = @{}
        foreach ($plugin in 'one', 'two') {
            "[tool_alias]`nmytool = `"${plugin}:tool`"`n[tools]`nmytool = `"1.0.0`"" | Out-File -FilePath $env:MISE_CONFIG_FILE -Encoding utf8NoBOM
            $out = & mise install --force mytool 2>&1 | Out-String
            if ($LASTEXITCODE -ne 0) {
                throw "mise install from $plugin failed: $out"
            }
            $script:dirs[$plugin] = (mise where mytool) | Select-Object -Last 1
        }
    }

    AfterAll {
        Set-Location $script:originalPath
        foreach ($name in $script:originalEnv.Keys) {
            if ($null -eq $script:originalEnv[$name]) {
                Remove-Item -Path "Env:\$name" -ErrorAction SilentlyContinue
            } else {
                [Environment]::SetEnvironmentVariable($name, $script:originalEnv[$name], 'Process')
            }
        }
    }

    It 'removes what the previous backend installed and keeps the current one' {
        $script:dirs['one'] | Should -Not -Be $script:dirs['two']
        (Split-Path $script:dirs['one'] -Parent) | Should -Be (Join-Path $env:MISE_DATA_DIR 'i')

        $out = & mise prune --dry-run 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $out
        $out | Should -Match 'one:tool@1\.0\.0 is prunable'
        $out | Should -Not -Match 'two:tool'
        Test-Path -LiteralPath $script:dirs['one'] | Should -BeTrue

        $out = & mise prune 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $out
        Test-Path -LiteralPath $script:dirs['one'] | Should -BeFalse -Because $out
        Test-Path -LiteralPath $script:dirs['two'] | Should -BeTrue -Because $out
        (mise where mytool | Select-Object -Last 1) | Should -Be $script:dirs['two']
    }
}
