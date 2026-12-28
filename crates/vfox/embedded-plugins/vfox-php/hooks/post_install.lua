local http = require("http")

--- Quote a string as a single POSIX shell word
local function shell_quote(value)
    return "'" .. string.gsub(value, "'", "'\\''") .. "'"
end

--- Homebrew prefix: honor HOMEBREW_PREFIX, else pick the one that exists
--- (/opt/homebrew on Apple Silicon, /usr/local on Intel)
local function homebrew_prefix_dir()
    local prefix = os.getenv("HOMEBREW_PREFIX")
    if prefix ~= nil and prefix ~= "" then
        return prefix
    end
    for _, candidate in ipairs({ "/opt/homebrew", "/usr/local" }) do
        local f = io.open(candidate .. "/Cellar", "r")
        if f ~= nil then
            f:close()
            return candidate
        end
    end
    return "/opt/homebrew"
end

--- Quote a string as one cmd.exe argument (Windows paths cannot contain `"`)
local function windows_quote(value)
    return '"' .. value .. '"'
end

-- Extensions the Unix build compiles in, enabled on Windows when the build
-- ships them. Order matters: exif needs mbstring loaded first.
local WINDOWS_EXTENSIONS = {
    "bz2",
    "curl",
    "fileinfo",
    "ftp",
    "gd",
    "gettext",
    "gmp",
    "intl",
    "mbstring",
    "exif",
    "mysqli",
    "openssl",
    "pdo_mysql",
    "pdo_pgsql",
    "pdo_sqlite",
    "soap",
    "sockets",
    "sodium",
    "sqlite3",
    "zip",
}

local function file_exists(path)
    local f = io.open(path, "rb")
    if f == nil then
        return false
    end
    f:close()
    return true
end

local function read_file(path)
    local f = io.open(path, "rb")
    if f == nil then
        return nil
    end
    local content = f:read("*a")
    f:close()
    return content
end

-- The PEAR installer php-src's `make install` runs. Most release tags do not
-- include it and download it from pear.php.net, which can answer with an empty
-- file. This is the file PHP's release tarballs ship, pinned to a commit of
-- PEAR's own repository.
local PEAR_INSTALLER = {
    url = "https://raw.githubusercontent.com/pear/pearweb_phars/72aa5f771f56aaf826641b21159453f993e44450/install-pear-nozlib.phar",
    sha256 = "a71349da29f1a6e3f0792695b167e582375a93c70c0e9d35e7c4675697c5f039",
}

-- Edits that let PHP releases which no longer get updates build with current
-- compilers and libraries, taken from how later PHP releases fixed the same
-- thing. `old` is matched literally and an edit is skipped when the file does
-- not contain it, or contains `unless`.
local SOURCE_PATCHES = {
    -- On macOS 27 the linker gives this check's program an entry point of 0
    -- (it is built with -fvisibility=hidden and has a function before main), so
    -- running it crashes and configure says "GD build test failed". PHP 8.0
    -- links the program without running it (PHP 7.4 and older)
    {
        file = "build/php.m4",
        old = 'AC_DEFUN([PHP_TEST_BUILD], [\n  old_LIBS=$LIBS\n  LIBS="$4 $LIBS"\n  AC_RUN_IFELSE(',
        new = 'AC_DEFUN([PHP_TEST_BUILD], [\n  old_LIBS=$LIBS\n  LIBS="$4 $LIBS"\n  AC_LINK_IFELSE(',
    },
    -- ICU 74 and later need C++17 (PHP 8.0 and older)
    {
        file = "ext/intl/config.m4",
        unless = "PHP_CXX_COMPILE_STDCXX(17",
        old = "PHP_CXX_COMPILE_STDCXX(11, mandatory, PHP_INTL_STDCXX)",
        new = [[AS_IF([$PKG_CONFIG icu-uc --atleast-version=74],[
    PHP_CXX_COMPILE_STDCXX(17, mandatory, PHP_INTL_STDCXX)
  ],[
    PHP_CXX_COMPILE_STDCXX(11, mandatory, PHP_INTL_STDCXX)
  ])]],
    },
    -- OpenSSL 3 removed RSA_SSLV23_PADDING (PHP 8.0 and older)
    {
        file = "ext/openssl/openssl.c",
        unless = "#ifdef RSA_SSLV23_PADDING",
        old = '\tREGISTER_LONG_CONSTANT("OPENSSL_SSLV23_PADDING", RSA_SSLV23_PADDING, CONST_CS|CONST_PERSISTENT);\n',
        new = "#ifdef RSA_SSLV23_PADDING\n"
            .. '\tREGISTER_LONG_CONSTANT("OPENSSL_SSLV23_PADDING", RSA_SSLV23_PADDING, CONST_CS|CONST_PERSISTENT);\n'
            .. "#endif\n",
    },
    -- libxml2 2.14 no longer reports XML_PARSER_ATTRIBUTE_VALUE, so entities in
    -- attributes were also passed to the character data handler. PEAR's
    -- package.xml has some, and PEAR failed to install (PHP 8.1 and older)
    {
        file = "ext/xml/compat.c",
        old = "(parser->parser->instate != XML_PARSER_ENTITY_VALUE && parser->parser->instate != XML_PARSER_ATTRIBUTE_VALUE)",
        new = "parser->parser->instate == XML_PARSER_CONTENT",
    },
    -- libxml2 2.14 removed ATTRIBUTE_UNUSED (PHP 8.0 and older)
    {
        file = "ext/libxml/libxml.c",
        old = "int compression ATTRIBUTE_UNUSED)",
        new = "int compression)",
    },
    -- libxml2 2.12 made the error handler's argument const (PHP 8.0 and older)
    {
        file = "ext/libxml/libxml.c",
        unless = "const xmlError *error",
        old = "PHP_LIBXML_API void php_libxml_structured_error_handler(void *userData, xmlErrorPtr error)\n",
        new = "#if LIBXML_VERSION >= 21200\n"
            .. "PHP_LIBXML_API void php_libxml_structured_error_handler(void *userData, const xmlError *error)\n"
            .. "#else\n"
            .. "PHP_LIBXML_API void php_libxml_structured_error_handler(void *userData, xmlErrorPtr error)\n"
            .. "#endif\n",
    },
}

--- Applies SOURCE_PATCHES to the PHP source in `sdkPath`
local function patch_source(sdkPath)
    for _, patch in ipairs(SOURCE_PATCHES) do
        local path = sdkPath .. "/" .. patch.file
        local content = read_file(path)
        if content ~= nil and (patch.unless == nil or not string.find(content, patch.unless, 1, true)) then
            local first, last = string.find(content, patch.old, 1, true)
            if first ~= nil then
                print("Patching " .. patch.file .. "...")
                local f, err = io.open(path, "wb")
                if f == nil then
                    error("Failed to write " .. path .. ": " .. tostring(err))
                end
                local wrote, write_err =
                    f:write(string.sub(content, 1, first - 1) .. patch.new .. string.sub(content, last + 1))
                local closed, close_err = f:close()
                if not wrote or not closed then
                    error("Failed to write " .. path .. ": " .. tostring(write_err or close_err))
                end
            end
        end
    end
end

--- C flags `version` needs with current compilers, or nil
local function legacy_cflags(version)
    local major, minor = string.match(version, "^(%d+)%.(%d+)")
    major, minor = tonumber(major), tonumber(minor)
    if major == nil or major > 8 or (major == 8 and minor >= 3) then
        return nil
    end
    -- PHP before 8.3 declares functions in a way C23 removed (bcmath's K&R
    -- parameter lists), and Autoconf 2.73 and GCC 15 select C23 by default
    local flags = "-std=gnu17"
    if major < 8 then
        -- PHP 7's configure tests omit `int` and includes. Clang 16 and GCC 14
        -- made those errors, so the tests fail and features go missing (e.g.
        -- -lresolv is not linked).
        flags = flags .. " -Wno-error=implicit-int -Wno-error=implicit-function-declaration"
    end
    return flags
end

--- Sets up the official prebuilt Windows binaries extracted to `sdkPath`:
--- writes a php.ini next to php.exe (where PHP looks for it) and installs
--- Composer with a composer.bat launcher.
local function post_install_windows(sdkPath)
    local ext_dir = sdkPath .. "\\ext"
    local lines = {
        "",
        "; Added by vfox-php",
        'extension_dir = "' .. ext_dir .. '"',
    }
    for _, name in ipairs(WINDOWS_EXTENSIONS) do
        if file_exists(ext_dir .. "\\php_" .. name .. ".dll") then
            table.insert(lines, "extension=" .. name)
        end
    end

    local ini_path = sdkPath .. "\\php.ini"
    if not file_exists(ini_path) then
        local base = read_file(sdkPath .. "\\php.ini-production") or ""
        local ini, err = io.open(ini_path, "wb")
        if ini == nil then
            error("Failed to write " .. ini_path .. ": " .. tostring(err))
        end
        ini:write(base .. table.concat(lines, "\r\n") .. "\r\n")
        ini:close()
    end

    install_composer(sdkPath .. "\\php.exe", sdkPath, windows_quote)

    local bat_path = sdkPath .. "\\composer.bat"
    if file_exists(sdkPath .. "\\composer") then
        local bat, err = io.open(bat_path, "wb")
        if bat == nil then
            error("Failed to write " .. bat_path .. ": " .. tostring(err))
        end
        bat:write('@"%~dp0php.exe" "%~dp0composer" %*\r\n')
        bat:close()
    end

    print("PHP installation complete!")
end

--- Compiles and installs PHP from source
--- @param ctx table Context provided by vfox
--- @field ctx.sdkInfo table SDK information with version and path
function PLUGIN:PostInstall(ctx)
    local sdkInfo = ctx.sdkInfo["php"]
    local version = sdkInfo.version
    local sdkPath = sdkInfo.path

    -- Windows installs prebuilt binaries (see PreInstall); nothing to compile
    if RUNTIME.osType == "windows" then
        post_install_windows(sdkPath)
        return
    end

    -- mise extracts tarball to sdkPath, with top-level directory stripped
    -- So sdkPath IS the source directory (php-src-php-X.Y.Z contents)

    local os_type = RUNTIME.osType
    local homebrew_prefix = homebrew_prefix_dir()

    -- Build environment and configure options
    local envPrefix = ""
    local configureOptions = "--prefix=" .. shell_quote(sdkPath)

    -- Common configure options
    local commonOptions = [[
        --enable-bcmath
        --enable-calendar
        --enable-dba
        --enable-exif
        --enable-fpm
        --enable-ftp
        --enable-gd
        --enable-intl
        --enable-mbregex
        --enable-mbstring
        --enable-mysqlnd
        --enable-pcntl
        --enable-shmop
        --enable-soap
        --enable-sockets
        --enable-sysvmsg
        --enable-sysvsem
        --enable-sysvshm
        --with-curl
        --with-mhash
        --with-mysqli=mysqlnd
        --with-pdo-mysql=mysqlnd
        --with-zlib
        --with-pear
        --without-pcre-jit
        --without-snmp
    ]]

    -- Clean up whitespace in common options (before inserting paths, which may contain spaces)
    commonOptions = string.gsub(commonOptions, "%s+", " ")
    configureOptions = configureOptions
        .. " "
        .. commonOptions
        .. " --sysconfdir="
        .. shell_quote(sdkPath)
        .. " --with-config-file-path="
        .. shell_quote(sdkPath)
        .. " --with-config-file-scan-dir="
        .. shell_quote(sdkPath .. "/conf.d")

    if os_type == "darwin" then
        configureOptions, envPrefix = configure_macos(configureOptions, homebrew_prefix)
    else
        configureOptions = configure_linux(configureOptions)
    end

    patch_source(sdkPath)
    local cflags = legacy_cflags(version)
    if cflags ~= nil then
        -- "-g -O2" is what configure uses when CFLAGS is unset
        envPrefix = envPrefix .. 'export CFLAGS="${CFLAGS--g -O2} ' .. cflags .. '" && '
    end

    -- Allow user to override configure options
    local extraOptions = os.getenv("PHP_EXTRA_CONFIGURE_OPTIONS")
    if extraOptions ~= nil and extraOptions ~= "" then
        configureOptions = configureOptions .. " " .. extraOptions
    end

    local userOptions = os.getenv("PHP_CONFIGURE_OPTIONS")
    if userOptions ~= nil and userOptions ~= "" then
        -- User provided full options, use those instead (but keep prefix)
        configureOptions = "--prefix=" .. shell_quote(sdkPath) .. " " .. userOptions
    end

    -- Run buildconf
    print("Running buildconf...")
    local buildconfCmd = string.format("cd %s && %s./buildconf --force", shell_quote(sdkPath), envPrefix)
    local status = os.execute(buildconfCmd)
    if status ~= 0 and status ~= true then
        error("Failed to run buildconf")
    end

    -- Run configure
    print("Configuring PHP with options...")
    local configureCmd = string.format("cd %s && %s./configure %s", shell_quote(sdkPath), envPrefix, configureOptions)
    status = os.execute(configureCmd)
    if status ~= 0 and status ~= true then
        error("Failed to configure PHP")
    end

    -- Build PHP
    print("Building PHP (this may take several minutes)...")
    local makeCmd = string.format(
        "cd %s && %smake -j$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 2)",
        shell_quote(sdkPath),
        envPrefix
    )
    status = os.execute(makeCmd)
    if status ~= 0 and status ~= true then
        error("Failed to build PHP")
    end

    provide_pear_installer(sdkPath)

    -- Install PHP
    print("Installing PHP...")
    local installCmd = string.format("cd %s && %smake install", shell_quote(sdkPath), envPrefix)
    status = os.execute(installCmd)
    if status ~= 0 and status ~= true then
        error("Failed to install PHP")
    end

    -- Create conf.d directory
    os.execute(string.format("mkdir -p %s", shell_quote(sdkPath .. "/conf.d")))
    local confFile = io.open(sdkPath .. "/conf.d/php.ini", "w")
    if confFile then
        confFile:write("# Add system-wide PHP configuration options here\n")
        confFile:close()
    end

    -- Install Composer
    install_composer(sdkPath .. "/bin/php", sdkPath .. "/bin", shell_quote)

    -- Clean up source files to save space
    print("Cleaning up source files...")
    local cleanCmd = string.format(
        "cd %s && rm -rf Zend ext sapi main TSRM build configure* aclocal* Makefile* 2>/dev/null",
        shell_quote(sdkPath)
    )
    os.execute(cleanCmd)

    print("PHP installation complete!")
end

--- Configure options for macOS with Homebrew
function configure_macos(configureOptions, homebrew_prefix)
    local envPrefix = ""
    local pkg_config_paths = {}

    -- Required packages
    -- Note: bzip2 doesn't have pkgconfig, freetype/libpng depend on it
    -- So we don't add freetype/libpng to PKG_CONFIG_PATH, instead rely on path-based detection
    local required_packages = {
        { name = "bison", path_only = true },
        { name = "re2c", path_only = true },
        { name = "icu4c", pkg_config = true },
        { name = "krb5", pkg_config = true },
        { name = "libedit", pkg_config = true },
        { name = "libxml2", pkg_config = true },
        { name = "openssl@3", pkg_config = true },
        { name = "zlib", pkg_config = true },
        { name = "libzip", pkg_config = true },
        { name = "oniguruma", pkg_config = true },
        { name = "sqlite", pkg_config = true },
        { name = "curl", pkg_config = true },
    }

    -- Check for versioned icu4c (icu4c@76, icu4c@77, icu4c@78, etc.)
    local icu_path = nil
    for v = 80, 70, -1 do
        local test_path = homebrew_prefix .. "/opt/icu4c@" .. v
        local f = io.open(test_path .. "/lib", "r")
        if f ~= nil then
            f:close()
            icu_path = test_path
            break
        end
    end
    if icu_path == nil then
        local f = io.open(homebrew_prefix .. "/opt/icu4c/lib", "r")
        if f ~= nil then
            f:close()
            icu_path = homebrew_prefix .. "/opt/icu4c"
        end
    end

    for _, pkg in ipairs(required_packages) do
        local pkg_path
        if pkg.name == "icu4c" then
            pkg_path = icu_path
        else
            pkg_path = homebrew_prefix .. "/opt/" .. pkg.name
        end

        if pkg_path ~= nil then
            -- Check for /bin for path_only packages, /lib for others
            local check_dir = pkg.path_only and "/bin" or "/lib"
            local f = io.open(pkg_path .. check_dir, "r")
            if f ~= nil then
                f:close()
                if pkg.pkg_config then
                    table.insert(pkg_config_paths, pkg_path .. "/lib/pkgconfig")
                end
                if pkg.path_only then
                    envPrefix = envPrefix .. "export PATH=" .. shell_quote(pkg_path .. "/bin") .. ':"$PATH" && '
                end
            else
                io.stderr:write("Warning: " .. pkg.name .. " not found at " .. pkg_path .. check_dir .. "\n")
            end
        else
            io.stderr:write("Warning: " .. pkg.name .. " not found\n")
        end
    end

    -- Build PKG_CONFIG_PATH
    if #pkg_config_paths > 0 then
        local existing_pkg = os.getenv("PKG_CONFIG_PATH") or ""
        local new_pkg = table.concat(pkg_config_paths, ":")
        if existing_pkg ~= "" then
            new_pkg = new_pkg .. ":" .. existing_pkg
        end
        envPrefix = envPrefix .. "export PKG_CONFIG_PATH=" .. shell_quote(new_pkg) .. " && "
    end

    -- Set FREETYPE2 flags to bypass pkg-config (bzip2 doesn't have .pc file)
    local freetype_path = homebrew_prefix .. "/opt/freetype"
    local f = io.open(freetype_path .. "/lib", "r")
    if f ~= nil then
        f:close()
        envPrefix = envPrefix
            .. "export FREETYPE2_CFLAGS="
            .. shell_quote("-I" .. freetype_path .. "/include/freetype2")
            .. " && "
        envPrefix = envPrefix
            .. "export FREETYPE2_LIBS="
            .. shell_quote("-L" .. freetype_path .. "/lib -lfreetype")
            .. " && "
    end

    -- Optional packages with configure flags
    local optional_packages = {
        { name = "gmp", flag = "--with-gmp" },
        { name = "libsodium", flag = "--with-sodium" },
        { name = "freetype", flag = "--with-freetype" },
        { name = "gettext", flag = "--with-gettext" },
        { name = "jpeg", flag = "--with-jpeg", path_name = "jpeg-turbo" },
        { name = "webp", flag = "--with-webp" },
        { name = "libpng", flag = "--with-png" },
        { name = "readline", flag = "--with-readline" },
        { name = "bzip2", flag = "--with-bz2" },
        { name = "libiconv", flag = "--with-iconv" },
        { name = "libpq", flag = "--with-pdo-pgsql" },
        { name = "openssl@3", flag = "--with-openssl" },
    }

    for _, pkg in ipairs(optional_packages) do
        local pkg_path = homebrew_prefix .. "/opt/" .. (pkg.path_name or pkg.name)
        local f = io.open(pkg_path .. "/lib", "r")
        if f ~= nil then
            f:close()
            configureOptions = configureOptions .. " " .. pkg.flag .. "=" .. shell_quote(pkg_path)
        else
            io.stderr:write("Info: " .. pkg.name .. " not found, skipping " .. pkg.flag .. "\n")
        end
    end

    -- Add external-gd only if libgd itself is installed (image libraries alone
    -- are not enough; without it PHP uses its bundled GD)
    local gd_lib = io.open(homebrew_prefix .. "/opt/gd/lib", "r")
    if gd_lib ~= nil then
        gd_lib:close()
        configureOptions = configureOptions .. " --with-external-gd"
    end

    -- Enable zip when libzip is installed, as configure_linux does. libzip is
    -- already on PKG_CONFIG_PATH above, which is how ext/zip finds it.
    -- Ask pkg-config in the same environment configure will run in (envPrefix
    -- exports the Homebrew PKG_CONFIG_PATH), so a lib dir without a usable
    -- libzip.pc does not enable --with-zip.
    local zip_check = os.execute(envPrefix .. "pkg-config --exists libzip 2>/dev/null")
    local has_libzip = zip_check == 0 or zip_check == true
    -- configure also accepts explicit LIBZIP_CFLAGS/LIBZIP_LIBS instead of a .pc file
    local zip_cflags = os.getenv("LIBZIP_CFLAGS")
    local zip_libs = os.getenv("LIBZIP_LIBS")
    if zip_cflags ~= nil and zip_cflags ~= "" and zip_libs ~= nil and zip_libs ~= "" then
        has_libzip = true
    end
    if has_libzip then
        configureOptions = configureOptions .. " --with-zip"
    else
        io.stderr:write("Info: libzip not found, skipping --with-zip\n")
    end

    return configureOptions, envPrefix
end

--- Configure options for Linux
function configure_linux(configureOptions)
    -- On Linux, most libraries are in standard paths
    configureOptions = configureOptions .. " --with-openssl --with-curl --with-readline --with-gettext"

    -- Only use external GD when libgd itself is present; otherwise PHP uses its bundled GD
    local gd_check = os.execute("pkg-config --exists gdlib 2>/dev/null")
    if gd_check == 0 or gd_check == true then
        configureOptions = configureOptions .. " --with-external-gd"
    end

    -- Check for PostgreSQL
    local pgsql_check = os.execute("pg_config --version 2>/dev/null")
    if pgsql_check == 0 or pgsql_check == true then
        configureOptions = configureOptions .. " --with-pdo-pgsql"
    end

    -- Check for libzip
    local zip_check = os.execute("pkg-config --exists libzip 2>/dev/null")
    if zip_check == 0 or zip_check == true then
        configureOptions = configureOptions .. " --with-zip"
    end

    return configureOptions
end

--- Install Composer
local function fetch_https_body(url)
    -- mise exposes try_get for errors-as-values; standalone vfox's get already
    -- uses that convention. Avoid pcall because mise's async HTTP can yield.
    local response, err
    if http.try_get ~= nil then
        response, err = http.try_get({ url = url })
    else
        response, err = http.get({ url = url })
    end
    if err ~= nil then
        return nil, err
    end
    if response == nil then
        return nil, "empty response"
    end
    if response.status_code ~= 200 then
        return nil, "HTTP " .. tostring(response.status_code)
    end

    return response.body
end

local function download_https_file(url, path)
    local body, err = fetch_https_body(url)
    if body == nil then
        return nil, err
    end

    local file, open_err = io.open(path, "wb")
    if file == nil then
        return nil, open_err
    end
    local wrote, write_err = file:write(body)
    local closed, close_err = file:close()
    if wrote == nil or closed == nil then
        os.remove(path)
        return nil, write_err or close_err
    end

    return true
end

--- Puts PEAR_INSTALLER where `make install` looks for it before downloading its
--- own copy. Does nothing when the source includes one or PEAR is disabled.
function provide_pear_installer(sdkPath)
    local path = sdkPath .. "/pear/install-pear-nozlib.phar"
    local makefile = read_file(sdkPath .. "/Makefile") or ""
    if file_exists(path) or not string.find(makefile, "install-pear-nozlib.phar", 1, true) then
        return
    end

    print("Downloading the PEAR installer...")
    -- Only a verified file gets the name make looks for, so an interrupted
    -- download is never mistaken for an installer the release includes
    local download = path .. ".download"
    -- Like fetch_https_body: mise's try_download_file and standalone vfox's
    -- download_file return the error
    local err
    if http.try_download_file ~= nil then
        local _
        _, err = http.try_download_file({ url = PEAR_INSTALLER.url }, download)
    else
        err = http.download_file({ url = PEAR_INSTALLER.url }, download)
    end
    if err ~= nil then
        os.remove(download)
        io.stderr:write("Warning: Failed to download the PEAR installer, leaving it to make: " .. tostring(err) .. "\n")
        return
    end

    local status = os.execute(
        string.format(
            "cd %s && sapi/cli/php -n -r %s",
            shell_quote(sdkPath),
            shell_quote(
                "exit(hash_file('sha256', 'pear/install-pear-nozlib.phar.download') === '"
                    .. PEAR_INSTALLER.sha256
                    .. "' ? 0 : 1);"
            )
        )
    )
    if status ~= 0 and status ~= true then
        os.remove(download)
        error("PEAR installer checksum verification failed")
    end
    local renamed, rename_err = os.rename(download, path)
    if not renamed then
        error("Failed to write " .. path .. ": " .. tostring(rename_err))
    end
end

--- Downloads and verifies the Composer installer, then installs composer
--- into `bin_dir`. `quote` quotes one argument for the platform's shell.
function install_composer(php_path, bin_dir, quote)
    print("Installing Composer...")

    local php_bin = quote(php_path)

    local installer_path = bin_dir .. "/composer-setup.php"
    local downloaded, download_err = download_https_file("https://getcomposer.org/installer", installer_path)
    if downloaded == nil then
        io.stderr:write("Warning: Failed to download Composer installer: " .. tostring(download_err) .. "\n")
        return
    end

    local expected_signature, signature_err = fetch_https_body("https://composer.github.io/installer.sig")
    if expected_signature == nil then
        os.remove(installer_path)
        error("Failed to download Composer installer signature: " .. tostring(signature_err))
    end
    expected_signature = string.gsub(expected_signature, "%s+", "")
    -- The signature is a SHA-384 hex digest; reject anything else since it is
    -- embedded in a shell command below
    if #expected_signature ~= 96 or string.find(expected_signature, "^%x+$") == nil then
        os.remove(installer_path)
        error("Composer installer signature is not a valid SHA-384 digest")
    end

    local php_path_literal = string.gsub(installer_path, "[\\']", "\\%0")
    local verify_cmd = string.format(
        "%s -r %s",
        php_bin,
        quote("if (hash_file('sha384', '" .. php_path_literal .. "') !== '" .. expected_signature .. "') { exit(1); }")
    )
    local status = os.execute(verify_cmd)
    if status ~= 0 and status ~= true then
        os.remove(installer_path)
        error("Composer installer signature verification failed")
    end

    local install_cmd =
        string.format("%s %s --install-dir=%s --filename=composer", php_bin, quote(installer_path), quote(bin_dir))
    status = os.execute(install_cmd)
    if status ~= 0 and status ~= true then
        io.stderr:write("Warning: Failed to install Composer\n")
    end

    -- Cleanup
    os.remove(installer_path)
end
