local http = require("http")
local json = require("json")

local util = {}

local metadata_url = "https://raw.githubusercontent.com/datacharmer/dbdeployer/master/downloads/tarball_list.json"
local downloads_url = "https://dev.mysql.com/downloads/mysql/"
local archives_url = "https://downloads.mysql.com/archives/community/"

local function shell_quote(value)
  return "'" .. tostring(value):gsub("'", "'\\''") .. "'"
end

local function run(cmd)
  local ok, reason, code = os.execute(cmd)
  if ok ~= true and ok ~= 0 then
    error("command failed (" .. tostring(code or reason) .. "): " .. cmd)
  end
end

local function exists(path)
  local f = io.open(path, "r")
  if f then
    f:close()
    return true
  end
  return false
end

local function split_version(version)
  local parts = {}
  for n in version:gmatch("%d+") do
    table.insert(parts, tonumber(n))
  end
  return parts
end

local function version_gt(a, b)
  local av = split_version(type(a) == "table" and a.version or a)
  local bv = split_version(type(b) == "table" and b.version or b)
  for i = 1, math.max(#av, #bv) do
    local ai = av[i] or 0
    local bi = bv[i] or 0
    if ai ~= bi then
      return ai > bi
    end
  end
  return false
end

local function target_os()
  if OS_TYPE == "darwin" or OS_TYPE == "macos" then
    return "Darwin"
  end
  return "Linux"
end

local function target_arch()
  if ARCH_TYPE == "arm64" or ARCH_TYPE == "aarch64" then
    return "arm64"
  end
  return "amd64"
end

-- http.get can yield while waiting on the network, and Lua 5.1 cannot yield
-- through pcall, so requests use http.try_get, which reports failures as a
-- second return value instead of raising.
-- Official vfox only has http.get (which also returns resp, err); mise adds try_get.
local function http_get(request)
  return (http.try_get or http.get)(request)
end

local function normalize_arch(arch)
  if arch == "arm64" or arch == "aarch64" then
    return "arm64"
  end
  if arch == "amd64" or arch == "x86_64" then
    return "amd64"
  end
  return arch
end

local function fetch_records()
  local resp, err = http_get({ url = metadata_url })
  if resp == nil then
    return nil, "failed to fetch MySQL tarball metadata: " .. tostring(err)
  end
  if resp.status_code ~= 200 then
    return nil, "failed to fetch MySQL tarball metadata: status " .. resp.status_code
  end
  local ok, decoded = pcall(json.decode, resp.body)
  if not ok or type(decoded) ~= "table" or type(decoded.Tarballs) ~= "table" then
    return nil, "failed to parse MySQL tarball metadata"
  end
  return decoded.Tarballs
end

-- The OS filter shared by the downloads and archives pages.
local function os_query()
  return "&os=" .. (target_os() == "Darwin" and "33" or "2")
end

local function fetch_page(url)
  -- MySQL's download page rejects generic HTTP client user agents.
  local resp, err = http_get({
    url = url,
    headers = { ["User-Agent"] = "curl/8.5.0" },
  })
  if resp and resp.status_code == 200 then
    return resp.body
  end

  -- Akamai intermittently rejects mise's native HTTP client while accepting curl.
  if resp and resp.status_code == 403 then
    local handle = io.popen("curl --fail --silent --show-error --location " .. shell_quote(url))
    local body = handle:read("*a")
    local curl_ok = handle:close()
    if curl_ok and body ~= "" then
      return body
    end
  end

  local reason = resp and ("status " .. resp.status_code) or tostring(err)
  return nil, "failed to fetch " .. url .. ": " .. reason
end

local function fetch_downloads(series)
  if series then
    return fetch_page(downloads_url .. "?version=" .. series .. os_query())
  end
  return fetch_page(downloads_url)
end

local function current_versions()
  local versions = {}
  local seen = {}
  local body = fetch_downloads()
  if not body then
    return versions
  end
  -- Respins carry a fourth component ("8.4.13.1 LTS"); keep it, since the
  -- respin replaces the three-part tarballs on the downloads page.
  for version in body:gmatch(">%s*(%d+%.%d+%.%d+%.?%d*)%s*[^<]*</option>") do
    if not seen[version] then
      seen[version] = true
      table.insert(versions, version)
    end
  end
  return versions
end

-- Finds this platform's full tarball for exactly `version` on a downloads or
-- archives page. Versions may have a fourth component (respins such as
-- 8.4.13.1), so the version in each file name is compared whole: 8.4.13 must
-- not pick up mysql-8.4.13.1-*.
local function find_tarball(body, version)
  local arch = target_arch() == "arm64" and (target_os() == "Darwin" and "arm64" or "aarch64") or "x86_64"
  for candidate, listed in body:gmatch("%((mysql%-(%d+%.%d+%.%d+%.?%d*)%-[^%)]+%.tar%.[gx]z)%)") do
    if listed == version and candidate:find(arch, 1, true) and not candidate:find("minimal", 1, true) then
      return candidate
    end
  end
  return nil
end

local function official_record(version)
  local series = version:match("^(%d+%.%d+)")
  if not series then
    return nil
  end

  local body, err = fetch_downloads(series)
  if not body then
    error(err)
  end
  local filename = find_tarball(body, version)
  if filename then
    return { version = version, filename = filename, series = series, official = true }
  end

  -- The downloads page shows only the newest release of each series, so a
  -- release drops off it once the next one (or a respin of it) ships. The
  -- archives page keeps it. Asked for a version it does not have, that page
  -- shows the newest release instead, which find_tarball rejects.
  body, err = fetch_page(archives_url .. "?version=" .. version .. os_query())
  if not body then
    error(err)
  end
  filename = find_tarball(body, version)
  if filename then
    return { version = version, filename = filename, series = series, official = true, archived = true }
  end
  return nil
end

local function mysql_records()
  local records = {}
  local os_name = target_os()
  local fetched = fetch_records()
  if not fetched then
    return records
  end
  for _, record in ipairs(fetched) do
    if record.flavor == "mysql" and record.minimal == false and record.OS == os_name then
      table.insert(records, record)
    end
  end
  return records
end

local function link_libaio_t64(root)
  if target_os() ~= "Linux" or exists(root .. "/lib/private/libaio.so.1") then
    return
  end

  local handle = io.popen("ldconfig -p 2>/dev/null | awk '$1 == \"libaio.so.1t64\" { print $NF; exit }'")
  local libaio = handle:read("*l")
  handle:close()
  if libaio and libaio ~= "" and exists(libaio) then
    -- Ubuntu 24.04 renamed the soname even though MySQL still requests libaio.so.1.
    run("ln -s " .. shell_quote(libaio) .. " " .. shell_quote(root .. "/lib/private/libaio.so.1"))
  end
end

function util.get_versions()
  local seen = {}
  local versions = {}
  for _, version in ipairs(current_versions()) do
    seen[version] = true
    table.insert(versions, { version = version })
  end
  for _, record in ipairs(mysql_records()) do
    if not seen[record.version] then
      seen[record.version] = true
      table.insert(versions, { version = record.version })
    end
  end
  table.sort(versions, version_gt)
  return versions
end

function util.record_for_version(version)
  if OS_TYPE == "windows" then
    error("The mysql plugin does not support Windows")
  end
  local records = {}
  for _, record in ipairs(mysql_records()) do
    if record.version == version then
      table.insert(records, record)
    end
  end
  if #records > 0 then
    local arch = target_arch()
    for _, record in ipairs(records) do
      if normalize_arch(record.arch) == arch then
        return record
      end
    end
    -- No archive for this architecture: do not hand back one that cannot run.
  end

  local record = official_record(version)
  if record then
    return record
  end
  error("No MySQL URL found for " .. version)
end

function util.download_url(record)
  if record.archived then
    return "https://cdn.mysql.com/archives/mysql-" .. record.series .. "/" .. record.filename
  end
  if record.official then
    return "https://cdn.mysql.com/Downloads/MySQL-" .. record.series .. "/" .. record.filename
  end
  local url = record.url
  local series, filename = url:match("^https://dev%.mysql%.com/get/Downloads/MySQL%-([^/]+)/(.+)$")
  if series and filename then
    return "https://cdn.mysql.com/archives/mysql-" .. series .. "/" .. filename
  end
  return url
end

function util.sha512(record)
  if record.checksum then
    return record.checksum:match("^SHA512:(.+)$")
  end
  return nil
end

-- Makes `dir`, a directory below `root`, the install directory. Its content moves by
-- rename: copying it onto `root` would write through a symlink the archive put at one
-- of the same names, to wherever that leads.
local function promote(root, dir)
  local parent, name = root:match("^(.*)/([^/]+)/*$")
  local staging = parent .. "/." .. name .. ".promote"
  run("test ! -L " .. shell_quote(dir))
  run("rm -rf " .. shell_quote(staging))
  run("mv " .. shell_quote(dir) .. " " .. shell_quote(staging))
  run("rm -rf " .. shell_quote(root))
  run("mv " .. shell_quote(staging) .. " " .. shell_quote(root))
end

function util.post_install(root)
  if not exists(root .. "/bin/mysql") then
    local handle = io.popen("find " .. shell_quote(root) .. " -mindepth 1 -maxdepth 1 -type d | head -1")
    local extracted = handle:read("*l")
    handle:close()
    if extracted == nil or extracted == "" or not exists(extracted .. "/bin/mysql") then
      error("Could not find extracted MySQL directory under " .. root)
    end

    promote(root, extracted)
  end

  link_libaio_t64(root)
  run("test -x " .. shell_quote(root .. "/bin/mysql"))
end

return util
