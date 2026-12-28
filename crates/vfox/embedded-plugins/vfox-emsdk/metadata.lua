PLUGIN = {}

PLUGIN.name = "emsdk"
PLUGIN.version = "1.0.0"
PLUGIN.homepage = "https://github.com/rektide/vfox-emsdk"
PLUGIN.license = "Apache 2.0"
PLUGIN.description = "Emscripten SDK - compiler toolchain to WebAssembly"

PLUGIN.minRuntimeVersion = "0.3.0"
PLUGIN.notes = {
    "Requires git, python3, and cmake for building from source",
    "First install may take several minutes to compile tools",
}

-- emsdk is a Python program. mise installs a configured python first and puts it
-- on PATH for the install hooks.
PLUGIN.depends = { "python" }

PLUGIN.legacyFilenames = {
    ".emsdk-version"
}
