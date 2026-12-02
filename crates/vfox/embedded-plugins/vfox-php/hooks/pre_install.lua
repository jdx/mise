local WINDOWS_DOWNLOADS = "https://downloads.php.net/~windows/releases/"

--- Escape a string for use inside a Lua pattern
local function pattern_escape(value)
    return (string.gsub(value, "%p", "%%%0"))
end

local function fetch(url)
    local http = require("http")
    local response, err
    if http.try_get ~= nil then
        response, err = http.try_get({ url = url })
    else
        response, err = http.get({ url = url })
    end
    if err ~= nil then
        return nil, tostring(err)
    end
    if response == nil then
        return nil, "empty response"
    end
    if response.status_code ~= 200 then
        return nil, "HTTP " .. tostring(response.status_code)
    end
    return response.body
end

--- windows.php.net builds x64 and x86. Windows on ARM runs the x64 build
--- under emulation, so it gets that one too.
local function windows_arch()
    -- mise reports Rust's "x86"; standalone vfox reports Go's "386"
    if RUNTIME.archType == "x86" or RUNTIME.archType == "386" then
        return "x86"
    end
    return "x64"
end

--- Finds the official non-thread-safe build of `version` on windows.php.net.
--- The file name carries the compiler (vc15, vs16, vs17, vs18, ...), which
--- changes between PHP minors (and is upper case, e.g. VC14, in old ones), so
--- it is looked up rather than computed.
--- Supported releases are listed with their SHA-256 in sha256sum.txt; older
--- ones are only in the archives directory, which publishes no checksums.
local function windows_download(version)
    local file_pattern = "php%-"
        .. pattern_escape(version)
        .. "%-nts%-Win32%-[vV][sScC]%d+%-"
        .. windows_arch()
        .. "%.zip"

    -- Fail rather than fall back to the unchecked archives when the checksum
    -- list cannot be fetched: supported releases are in both places.
    local sums, sums_err = fetch(WINDOWS_DOWNLOADS .. "sha256sum.txt")
    if sums == nil then
        error("Failed to fetch PHP checksums from windows.php.net: " .. sums_err)
    end
    for line in string.gmatch(sums, "[^\r\n]+") do
        local sha256, file = string.match(line, "^(%x+)%s+%*?(" .. file_pattern .. ")%s*$")
        if file ~= nil then
            return { url = WINDOWS_DOWNLOADS .. file, sha256 = string.lower(sha256) }
        end
    end

    local listing, err = fetch(WINDOWS_DOWNLOADS .. "archives/")
    if listing == nil then
        error("Failed to list PHP builds on windows.php.net: " .. err)
    end
    local file = string.match(listing, file_pattern)
    if file == nil then
        error(
            "windows.php.net has no prebuilt PHP "
                .. version
                .. " for Windows "
                .. windows_arch()
                .. " (see https://windows.php.net/download/)"
        )
    end
    return { url = WINDOWS_DOWNLOADS .. "archives/" .. file }
end

--- Returns pre-install information for PHP
--- @param ctx table Context provided by vfox
--- @return table Pre-install info
function PLUGIN:PreInstall(ctx)
    local version = ctx.version

    -- PHP's Unix build (buildconf/configure/make) cannot run on Windows, so
    -- Windows installs the official prebuilt binaries instead
    if RUNTIME.osType == "windows" then
        local download = windows_download(version)
        return {
            version = version,
            url = download.url,
            sha256 = download.sha256,
        }
    end

    -- Download from GitHub php-src releases
    return {
        version = version,
        url = "https://github.com/php/php-src/archive/php-" .. version .. ".tar.gz",
    }
end
