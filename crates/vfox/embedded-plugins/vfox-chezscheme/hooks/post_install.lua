--- Splits a version such as "10.0.0", "9.5.8a" or "9.5" into numbers.
--- @param version string|nil
--- @return number major, number minor, number patch (0 when missing)
local function parse_version(version)
    local major, minor, patch = tostring(version):match("^(%d+)%.(%d+)%.?(%d*)")
    if not major then
        error("Cannot determine the Chez Scheme version being installed: " .. tostring(version))
    end
    return tonumber(major) or 0, tonumber(minor) or 0, tonumber(patch) or 0
end

--- Called after extraction to compile Chez Scheme from source.
--- @param ctx {rootPath: string, sdkInfo: table}  (rootPath is the installation root path)
function PLUGIN:PostInstall(ctx)
    local os_type = RUNTIME.osType

    -- Windows uses the .exe installer, not source compilation
    if os_type == "windows" then
        print("Windows installation requires the ChezScheme.exe installer from GitHub releases")
        print("Please download and run it manually from:")
        print("https://github.com/cisco/ChezScheme/releases")
        return
    end

    local root_path = ctx.rootPath

    -- The tarball extracts with contents at root level (no top-level directory to strip)
    -- We need to run configure and make install
    print("Compiling Chez Scheme from source...")

    -- Configure with install prefix. Extra options go only to the releases that
    -- need and accept them: older configure scripts reject options they do not
    -- know ("option ... unrecognized", exit 1).
    local major, minor, patch =
        parse_version(ctx.sdkInfo and ctx.sdkInfo[PLUGIN.name] and ctx.sdkInfo[PLUGIN.name].version)
    local configure_args = " --installprefix=" .. root_path

    -- 10.0.0 and 10.1.0 bundle a zuo whose `zuo_signal_received()` handler is
    -- declared without parameters. GCC 15 defaults to C23, where `()` means
    -- `(void)`, so assigning it to `sa_handler` is an incompatible-pointer-types
    -- error. Upstream fixed it in 10.2.0. `CFLAGS+=` (10.x configure only) appends
    -- to the default CFLAGS, and so to the CC_FOR_BUILD that compiles zuo; the
    -- flag turns the error back into the warning older compilers gave.
    if major == 10 and minor <= 1 then
        configure_args = configure_args .. " CFLAGS+=-Wno-incompatible-pointer-types"
    end

    -- Without the X11 headers (libx11-dev) the expeditor does not compile on
    -- Linux. configure only auto-disables X11 on macOS, and only knows
    -- --disable-x11 since 9.5.2. It just drops X11 clipboard support.
    if os_type ~= "darwin" and (major > 9 or (major == 9 and (minor > 5 or (minor == 5 and patch >= 2)))) then
        configure_args = configure_args .. " --disable-x11"
    end

    local configure_cmd = "cd " .. root_path .. " && ./configure" .. configure_args
    print("Running: " .. configure_cmd)
    local result = os.execute(configure_cmd)
    if result ~= 0 and result ~= true then
        error("Configure failed")
    end

    -- Build
    local make_cmd = "cd " .. root_path .. " && make"
    print("Running: make")
    result = os.execute(make_cmd)
    if result ~= 0 and result ~= true then
        error("Make failed")
    end

    -- Install to the prefix directory
    local install_cmd = "cd " .. root_path .. " && make install"
    print("Running: make install")
    result = os.execute(install_cmd)
    if result ~= 0 and result ~= true then
        error("Make install failed")
    end

    -- Clean up build artifacts to save space (optional)
    os.execute(
        "cd "
            .. root_path
            .. " && rm -rf boot c examples mats s unicode workarea Makefile configure LOG NOTICE 2>/dev/null"
    )

    print("Chez Scheme compilation complete!")
end
