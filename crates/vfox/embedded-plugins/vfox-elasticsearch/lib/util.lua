local http = require("http")
local json = require("json")

local util = {}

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
  local av = split_version(a.version)
  local bv = split_version(b.version)
  for i = 1, math.max(#av, #bv) do
    local ai = av[i] or 0
    local bi = bv[i] or 0
    if ai ~= bi then
      return ai > bi
    end
  end
  return false
end

local function version_gte(version, min_version)
  local av = split_version(version)
  local bv = split_version(min_version)
  for i = 1, math.max(#av, #bv) do
    local ai = av[i] or 0
    local bi = bv[i] or 0
    if ai ~= bi then
      return ai > bi
    end
  end
  return true
end

--- Map of version -> release date from Elastic's official product_versions API.
--- A failure only means no dates are reported.
local function release_dates()
  local dates = {}
  local resp, err = http.try_get({ url = "https://www.elastic.co/api/product_versions" })
  if err ~= nil or resp.status_code ~= 200 then
    return dates
  end
  local ok, data = pcall(json.decode, resp.body)
  if not ok or type(data) ~= "table" or type(data[1]) ~= "table" then
    return dates
  end
  for _, entry in ipairs(data[1]) do
    local date = entry.date
    if type(entry.title) == "string" and entry.title:match("^Elasticsearch ") and entry.version_number and type(date) == "string" then
      if date:match("^%d%d%d%d%-%d%d%-%d%d$") then
        date = date .. "T00:00:00Z"
      end
      if date:match("^%d%d%d%d%-%d%d%-%d%dT") then
        dates[entry.version_number] = date
      end
    end
  end
  return dates
end

function util.get_versions()
  local versions = {}
  local seen = {}
  local dates = release_dates()
  for page = 1, 5 do
    local resp, err = http.get({
      url = "https://api.github.com/repos/elastic/elasticsearch/tags?per_page=100&page=" .. page,
    })
    if err ~= nil then
      error("failed to fetch Elasticsearch tags: " .. err)
    end
    if resp.status_code ~= 200 then
      error("failed to fetch Elasticsearch tags: status " .. resp.status_code)
    end

    local tags = json.decode(resp.body)
    if #tags == 0 then
      break
    end
    for _, tag in ipairs(tags) do
      local version = tag.name:match("^v(%d+%.%d+%.%d+)$")
      if version and not seen[version] then
        seen[version] = true
        table.insert(versions, { version = version, created_at = dates[version] })
      end
    end
  end

  table.sort(versions, version_gt)
  return versions
end

function util.download_url(version)
  if not version_gte(version, "7.0.0") then
    if version_gte(version, "2.4.7") then
      return "https://artifacts.elastic.co/downloads/elasticsearch/elasticsearch-" .. version .. ".tar.gz"
    end
    return "https://download.elastic.co/elasticsearch/elasticsearch/elasticsearch-" .. version .. ".tar.gz"
  end

  local os_name = "linux"
  if OS_TYPE == "darwin" or OS_TYPE == "macos" then
    os_name = "darwin"
  end

  local arch = "x86_64"
  if ARCH_TYPE == "arm64" or ARCH_TYPE == "aarch64" then
    arch = "aarch64"
  end

  return "https://artifacts.elastic.co/downloads/elasticsearch/elasticsearch-"
    .. version
    .. "-"
    .. os_name
    .. "-"
    .. arch
    .. ".tar.gz"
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

function util.post_install(root, version)
  local extracted = root .. "/elasticsearch-" .. version
  if exists(extracted .. "/bin/elasticsearch") then
    run("find " .. shell_quote(extracted) .. " -name '*.exe' -delete")
    run("find " .. shell_quote(extracted) .. " -name '*.bat' -delete")
    promote(root, extracted)
  end
  run("test -x " .. shell_quote(root .. "/bin/elasticsearch"))
end

return util
