local http = require("http")
local json = require("json")

--- Get the available version list from GitHub releases.
--- @param ctx table Empty table, no data provided. Always {}.
--- @return table Version list
function PLUGIN:Available(ctx)
    local result = {}

    -- Unauthenticated GitHub API requests are limited to 60 per hour per IP, which
    -- shared CI runners exhaust (the API then answers 403). Authenticate when a
    -- token is available.
    local headers = {
        ["Accept"] = "application/vnd.github.v3+json",
    }
    local token = os.getenv("GITHUB_TOKEN") or os.getenv("GH_TOKEN")
    if token and token ~= "" then
        headers["Authorization"] = "Bearer " .. token
    end
    local page = 1
    local per_page = 100

    while true do
        local url = "https://api.github.com/repos/Azure/azure-functions-core-tools/releases?per_page="
            .. per_page
            .. "&page="
            .. page
        local resp = http.get({
            url = url,
            headers = headers,
        })

        if resp.status_code ~= 200 then
            if page == 1 then
                error(
                    "Failed to fetch releases from GitHub: "
                        .. resp.status_code
                        .. " (set GITHUB_TOKEN to avoid API rate limits)"
                )
            end
            break
        end

        local releases = json.decode(resp.body)
        if #releases == 0 then
            break
        end

        for _, release in ipairs(releases) do
            if not release.prerelease and not release.draft then
                local version = release.tag_name
                table.insert(result, {
                    version = version,
                    note = release.name or "",
                    created_at = type(release.published_at) == "string" and release.published_at or nil,
                })
            end
        end

        page = page + 1
        -- Limit to avoid too many API calls
        if page > 5 then
            break
        end
    end

    return result
end
