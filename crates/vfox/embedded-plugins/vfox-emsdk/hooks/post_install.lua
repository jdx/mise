local os = require("os")

local function shell_quote(value)
    return "'" .. value:gsub("'", "'\\''") .. "'"
end

-- Runs Python rather than looking for it on PATH: Windows has a `python` that
-- only opens the Microsoft Store and exits with an error.
local function has_python()
    local ret
    if RUNTIME.osType == "windows" then
        ret = os.execute("python --version >nul 2>nul")
    else
        ret = os.execute(
            '"${EMSDK_PYTHON:-python3}" --version >/dev/null 2>&1 || python --version >/dev/null 2>&1'
        )
    end
    return ret == true or ret == 0
end

function PLUGIN:PostInstall(ctx)
    local sdkInfo = ctx.sdkInfo and ctx.sdkInfo[PLUGIN.name] or ctx
    local mainPath = sdkInfo.path
    local version = sdkInfo.version

    local extracted_dir = "emsdk-main"
    local extracted_path = mainPath .. "/" .. extracted_dir

    local f = io.open(extracted_path .. "/emsdk", "r")
    if f then
        f:close()
        if RUNTIME.osType == "windows" then
            os.execute('xcopy "' .. extracted_path .. '\\*" "' .. mainPath .. '\\" /E /I /Y 2>nul')
            os.execute('rmdir /S /Q "' .. extracted_path .. '" 2>nul')
        else
            os.execute('sh -c \'mv "' .. extracted_path .. '"/* "' .. mainPath .. '/" 2>/dev/null || true\'')
            os.execute('sh -c \'mv "' .. extracted_path .. '/.[!.]* "' .. mainPath .. '/" 2>/dev/null || true\'')
            os.execute('rmdir "' .. extracted_path .. '" 2>/dev/null || true')
        end
    end

    local emsdk_cmd
    if RUNTIME.osType == "windows" then
        emsdk_cmd = "emsdk.bat"
    else
        emsdk_cmd = "./emsdk"
    end

    if not version or not version:match("^[%w%._%-]+$") then
        error("Invalid emscripten version: " .. tostring(version))
    end
    local install_version = version
    local ret
    if RUNTIME.osType == "windows" then
        ret = os.execute('cmd /c "cd /d ' .. mainPath .. ' && ' .. emsdk_cmd .. ' install ' .. install_version .. '"')
    else
        os.execute('chmod +x "' .. mainPath .. '/emsdk"')
        ret = os.execute('cd "' .. mainPath .. '" && ' .. emsdk_cmd .. ' install ' .. shell_quote(install_version))
    end

    if ret ~= true and ret ~= 0 then
        local message = "Failed to install emscripten version " .. install_version
        if not has_python() then
            message = message
                .. ": emsdk needs Python, and no working Python was found on PATH."
                .. " Install Python, or add it to the project with `mise use python`, then try again"
        end
        error(message)
    end

    if RUNTIME.osType == "windows" then
        ret = os.execute('cmd /c "cd /d ' .. mainPath .. ' && ' .. emsdk_cmd .. ' activate ' .. install_version .. '"')
    else
        ret = os.execute('cd "' .. mainPath .. '" && ' .. emsdk_cmd .. ' activate ' .. shell_quote(install_version))
    end

    if ret ~= true and ret ~= 0 then
        error("Failed to activate emscripten version " .. install_version)
    end
end
