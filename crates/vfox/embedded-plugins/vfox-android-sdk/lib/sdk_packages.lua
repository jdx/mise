--- SDK packages requested with the `packages` tool option.
local M = {}

--- Package names from the `packages` option: a list, or a comma-separated string.
--- @param options table
--- @return string[]
function M.requested(options)
    local value = options.packages or {}
    if type(value) == "string" then
        local list = {}
        for name in value:gmatch("[^,%s]+") do
            table.insert(list, name)
        end
        value = list
    end
    if type(value) ~= "table" then
        error("The packages option must be a list of SDK package names")
    end

    for _, name in ipairs(value) do
        -- Names reach a shell command and become directories under the SDK root.
        if type(name) ~= "string" or not name:match("^%w[%w%._;%-]*$") or name:find("..", 1, true) then
            error("Invalid Android SDK package name in the packages option: " .. tostring(name))
        end
    end

    return value
end

--- Requested packages that are not installed. sdkmanager installs
--- "platforms;android-36" into <sdk root>/platforms/android-36.
--- @param sdk_root string
--- @param options table
--- @return string[]
function M.missing(sdk_root, options)
    local file = require("file")
    local missing = {}

    for _, name in ipairs(M.requested(options)) do
        local dir = sdk_root
        for part in name:gmatch("[^;]+") do
            dir = file.join_path(dir, part)
        end
        local installed = file.exists(file.join_path(dir, "package.xml"))
        -- The command-line tools mise unpacks itself have no package.xml. Other
        -- packages can hold source.properties after an interrupted install.
        if not installed and name:match("^cmdline%-tools;") then
            installed = file.exists(file.join_path(dir, "source.properties"))
        end
        if not installed then
            table.insert(missing, name)
        end
    end

    return missing
end

--- Install the requested packages that are missing. Installed packages are left
--- alone, so other versions stay and nothing is updated.
--- @param sdk_root string
--- @param sdkmanager string
--- @param options table
function M.install(sdk_root, sdkmanager, options)
    local missing = M.missing(sdk_root, options)
    if #missing == 0 then
        return
    end

    -- Ask here rather than leave it to sdkmanager: from cmdline-tools 23 it hands
    -- over to the Android CLI, which cannot be relied on to ask.
    local accepted = os.getenv("ANDROID_SDK_ACCEPT_LICENSES")
    if accepted ~= "1" and accepted ~= "true" then
        error(
            "Installing Android SDK packages requires accepting Google's licenses "
                .. "(https://developer.android.com/studio/terms). "
                .. "If you accept them, set ANDROID_SDK_ACCEPT_LICENSES=1 and run `mise install` again."
        )
    end

    local args = { '"' .. sdkmanager .. '"', '"--sdk_root=' .. sdk_root .. '"' }
    for _, name in ipairs(missing) do
        table.insert(args, '"' .. name .. '"')
    end

    -- Older versions of sdkmanager prompt for each license, and mise gives hooks
    -- no terminal, so pipe the answers in. A file would have to go through
    -- io.open, which cannot reach non-ASCII paths on some Windows builds.
    local answers = "yes"
    if RUNTIME.osType == "windows" then
        -- A bare `echo y |` sends "y " with a trailing space.
        answers = '2>nul cmd /d /c "for /l %i in (1,1,100) do @echo y"'
    end

    -- sdkmanager can exit 0 after skipping a package, so check the files instead
    -- of the exit code.
    os.execute(answers .. " | " .. table.concat(args, " "))

    local still_missing = M.missing(sdk_root, options)
    if #still_missing > 0 then
        error("Failed to install Android SDK packages: " .. table.concat(still_missing, ", "))
    end
end

return M
