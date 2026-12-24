--- Report an install that lacks a package from the `packages` option, so mise
--- runs PostInstall on it again.
--- @param ctx {path: string, version: string, options: table}
function PLUGIN:MiseInstallSatisfied(ctx)
    -- mise treats a hook error as a current install. Report it as unsatisfied so
    -- PostInstall raises it where the user sees it.
    local ok, missing = pcall(require("sdk_packages").missing, ctx.path, ctx.options)
    if not ok then
        return { satisfied = false, reason = tostring(missing) }
    end
    if #missing > 0 then
        return { satisfied = false, reason = "missing SDK packages: " .. table.concat(missing, ", ") }
    end
    return { satisfied = true }
end
