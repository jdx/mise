--- Installs bpkg by copying bash scripts to bin directory
--- @param ctx table Context provided by vfox
function PLUGIN:PostInstall(ctx)
    local cmd = require("cmd")

    local sdkInfo = ctx.sdkInfo["bpkg"]
    local path = sdkInfo.path
    local version = sdkInfo.version

    -- The tarball may extract to bpkg-{version}/ or directly to path
    -- Check which case we have
    local srcDir = path .. "/bpkg-" .. version
    local file = io.open(srcDir .. "/bpkg.sh", "r")
    if file then
        file:close()
    else
        -- Files are directly in path
        srcDir = path
    end

    -- The files have to be where they appear to be. A link among these could lead elsewhere
    -- once `bin/` below is replaced or something is moved into it, and `mv` would follow it
    -- and take files from there.
    for _, part in ipairs({ srcDir, srcDir .. "/lib", srcDir .. "/bpkg.sh" }) do
        cmd.exec("test ! -L '" .. part .. "'")
    end

    -- Create bin directory. Everything moves into an empty one by rename: copying onto a
    -- name the archive already had, or through a `bin` link it shipped, would write wherever
    -- that link leads.
    cmd.exec("rm -rf '" .. path .. "/bin'")
    cmd.exec("mkdir -p '" .. path .. "/bin'")

    -- bpkg uses symlinks to lib/ directory, so we need to:
    -- 1. Move the lib directory
    -- 2. Move the main bpkg.sh script
    -- 3. Move the symlinks (they point to lib/)

    -- Move lib directory
    cmd.exec("mv '" .. srcDir .. "/lib' '" .. path .. "/bin/lib'")

    -- Move main script
    cmd.exec("mv '" .. srcDir .. "/bpkg.sh' '" .. path .. "/bin/bpkg.sh'")

    -- Move all symlinks (they'll still point to lib/ which we moved)
    local scripts = {
        "bpkg",
        "bpkg-env",
        "bpkg-getdeps",
        "bpkg-init",
        "bpkg-install",
        "bpkg-json",
        "bpkg-list",
        "bpkg-package",
        "bpkg-run",
        "bpkg-show",
        "bpkg-source",
        "bpkg-suggest",
        "bpkg-term",
        "bpkg-update",
        "bpkg-utils",
        "bpkg-realpath",
    }

    for _, script in ipairs(scripts) do
        local src = srcDir .. "/" .. script
        local dst = path .. "/bin/" .. script
        -- A rename keeps a symlink as a symlink; older releases lack some scripts
        cmd.exec("mv '" .. src .. "' '" .. dst .. "' 2>/dev/null || true")
    end

    -- Make all scripts executable. `chmod` follows links, so only regular files get it.
    cmd.exec("chmod +x '" .. path .. "/bin/bpkg.sh'")
    cmd.exec("find '" .. path .. "/bin/lib' -type f -name '*.sh' -exec chmod +x {} \\;")

    -- Verify main bpkg script was installed
    local file = io.open(path .. "/bin/bpkg.sh", "r")
    if file then
        file:close()
    else
        error("Failed to install bpkg - main script not found at " .. path .. "/bin/bpkg.sh")
    end
end
