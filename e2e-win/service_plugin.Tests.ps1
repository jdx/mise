Describe 'bootstrap services of a plugin' {
    BeforeAll {
        $script:OriginalDir = Get-Location
        $script:Original = @{}
        $apps = Join-Path $TestDrive 'apps'
        $vars = @{
            MISE_EXPERIMENTAL         = '1'
            MISE_TRUSTED_CONFIG_PATHS = "$TestDrive"
            MISE_DATA_DIR             = Join-Path $TestDrive 'data'
            MISE_STATE_DIR            = Join-Path $TestDrive 'state'
            FAKE_APPS                 = $apps
        }
        foreach ($name in $vars.Keys) {
            $script:Original[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
            [Environment]::SetEnvironmentVariable($name, $vars[$name], 'Process')
        }
        Set-Location TestDrive:

        $plugin = Join-Path $TestDrive 'data\plugins\ps5-apps'
        New-Item -ItemType Directory -Force $apps, (Join-Path $plugin 'hooks') | Out-Null
        'PLUGIN = { name = "ps5-apps", version = "0.1.0" }' |
            Out-File (Join-Path $plugin 'metadata.lua') -Encoding utf8NoBOM
        "[service-manager]`naction_timeout = `"2s`"" |
            Out-File (Join-Path $plugin 'mise.plugin.toml') -Encoding utf8NoBOM
        # The state of an app is the text of its file.
        @'
function PLUGIN:ServiceStatus(ctx)
  local services = {}
  for _, service in ipairs(ctx.services) do
    local f = io.open(os.getenv("FAKE_APPS") .. "\\" .. service.name, "r")
    if f then
      local state = f:read("*l")
      f:close()
      if state == "outdated" then
        table.insert(services, { name = service.name, state = "running", needs_restart = true })
      else
        table.insert(services, { name = service.name, state = state })
      end
    end
  end
  return { services = services }
end
'@ | Out-File (Join-Path $plugin 'hooks\service_status.lua') -Encoding utf8NoBOM
        foreach ($hook in @(@('start', 'Start', 'running'), @('stop', 'Stop', 'stopped'))) {
            @"
function PLUGIN:Service$($hook[1])(ctx)
  local apps = os.getenv("FAKE_APPS") .. "\\"
  local log = io.open(apps .. "log", "a")
  log:write("$($hook[0]) " .. ctx.service.name .. "\n")
  log:close()
  if ctx.service.name == "hangs" then require("cmd").exec("ping -n 60 127.0.0.1") end
  if ctx.service.name == "fails" then error("the console refused", 0) end
  local f = io.open(apps .. ctx.service.name, "w")
  f:write("$($hook[2])\n")
  f:close()
end
"@ | Out-File (Join-Path $plugin "hooks\service_$($hook[0]).lua") -Encoding utf8NoBOM
        }

        function Set-App($name, $state) { Set-Content (Join-Path $apps $name) $state }
        function Get-Calls {
            $log = Join-Path $apps 'log'
            if (-not (Test-Path $log)) { return '' }
            $calls = (Get-Content $log) -join ','
            Remove-Item $log
            $calls
        }
    }

    AfterAll {
        Set-Location $script:OriginalDir
        foreach ($name in $script:Original.Keys) {
            if ($null -eq $script:Original[$name]) {
                Remove-Item "Env:$name" -ErrorAction Ignore
            } else {
                [Environment]::SetEnvironmentVariable($name, $script:Original[$name], 'Process')
            }
        }
    }

    It 'starts, stops and restarts what differs' {
        Set-App websrv stopped
        Set-App ftp running
        Set-App shell outdated
        @'
[bootstrap.services]
"ps5-apps:websrv" = {}
"ps5-apps:ftp" = { state = "stopped" }
"ps5-apps:shell" = {}
'@ | Out-File mise.toml -Encoding utf8NoBOM
        $dry = mise bootstrap services apply --dry-run 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $dry
        $dry | Should -BeLike '*would restart service ps5-apps:shell*'
        Get-Calls | Should -Be ''
        $out = mise bootstrap services apply --yes 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $out
        Get-Calls | Should -Be 'start websrv,stop ftp,stop shell,start shell'
        mise bootstrap services status --missing 2>&1 | Out-Null
        $LASTEXITCODE | Should -Be 0
    }

    It 'stops a hook that hangs and applies the other services' {
        foreach ($app in 'hangs', 'fails', 'websrv') { Set-App $app stopped }
        @'
[bootstrap.services]
"ps5-apps:hangs" = {}
"ps5-apps:fails" = {}
"ps5-apps:unreported" = {}
"ps5-apps:websrv" = {}
'@ | Out-File mise.toml -Encoding utf8NoBOM
        $time = Measure-Command { $script:out = mise bootstrap services apply --yes 2>&1 | Out-String }
        $LASTEXITCODE | Should -Not -Be 0 -Because $script:out
        $time.TotalSeconds | Should -BeLessThan 40
        $script:out | Should -BeLike '*the console refused*'
        $script:out | Should -BeLike '*ServiceStart of plugin ps5-apps*'
        $script:out | Should -BeLike '*did not report it*'
        Get-Calls | Should -Be 'start hangs,start fails,start websrv'
    }

    It 'leaves a name with a colon to Windows with scope = "system"' {
        @'
[bootstrap.services."mise-e2e:missing"]
scope = "system"
'@ | Out-File mise.toml -Encoding utf8NoBOM
        $out = mise bootstrap services status 2>&1 | Out-String
        $out | Should -BeLike '*service not found*'
    }
}
