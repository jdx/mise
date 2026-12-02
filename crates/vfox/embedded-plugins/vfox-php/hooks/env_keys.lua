--- Returns environment variables for PHP
--- @param ctx table Context provided by vfox
--- @return table Environment configuration
function PLUGIN:EnvKeys(ctx)
    local sdkInfo = ctx.sdkInfo["php"]
    local installDir = sdkInfo.path

    -- The prebuilt Windows binaries keep php.exe (and composer.bat) at the root
    if RUNTIME.osType == "windows" then
        return {
            { key = "PATH", value = installDir },
            { key = "PATH", value = installDir .. "\\.composer\\vendor\\bin" },
            { key = "COMPOSER_HOME", value = installDir .. "\\.composer" },
        }
    end

    local envs = {
        {
            key = "PATH",
            value = installDir .. "/bin",
        },
        {
            key = "PATH",
            value = installDir .. "/sbin",
        },
        {
            key = "PATH",
            value = installDir .. "/.composer/vendor/bin",
        },
        {
            key = "COMPOSER_HOME",
            value = installDir .. "/.composer",
        },
    }

    -- Add LD_LIBRARY_PATH on Linux
    if RUNTIME.osType == "linux" then
        table.insert(envs, {
            key = "LD_LIBRARY_PATH",
            value = installDir .. "/lib",
        })
    end

    return envs
end
