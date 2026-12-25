---
description: "Install CMake with mise and define configure, build and clean tasks for a C++ project."
---

# C++ and CMake

Pin CMake and Ninja for a C++ project, configure compiler flags and
`compile_commands.json` in `[env]`, check host build prerequisites with
`[doctor.checks]`, and run configure, build, test, and clean as cached tasks.

A C++ compiler must already be installed through your operating system's
development tools, because CMake and Ninja do not install a compiler.

## Build and test a CMake project {#a-c-project-with-cmake}

This recipe pairs CMake with Ninja so builds run in parallel by default and
generates `build/compile_commands.json` for language servers such as `clangd`:

```toml [mise.toml]
[tools]
cmake = "4"
ninja = "1"

[env]
CMAKE_GENERATOR = "Ninja"
CMAKE_BUILD_TYPE = { default = "Debug" }
CMAKE_EXPORT_COMPILE_COMMANDS = "ON"

[tasks.configure]
description = "Configure the CMake build with Ninja"
sources = ["CMakeLists.txt"]
outputs = [
  "build/{{ env.CMAKE_BUILD_TYPE }}/build.ninja",
  "build/{{ env.CMAKE_BUILD_TYPE }}/compile_commands.json",
]
run = "cmake -S . -B build/{{ env.CMAKE_BUILD_TYPE }} -DCMAKE_BUILD_TYPE={{ env.CMAKE_BUILD_TYPE }}"

[tasks.build]
description = "Build the project"
alias = "b"
depends = ["configure"]
sources = [
  "CMakeLists.txt",
  "build/{{ env.CMAKE_BUILD_TYPE }}/build.ninja",
  "src/**/*",
]
outputs = ["build/{{ env.CMAKE_BUILD_TYPE }}/app{% if os() == 'windows' %}.exe{% endif %}"]
run = "cmake --build build/{{ env.CMAKE_BUILD_TYPE }}"

[tasks.test]
description = "Run tests with CTest"
alias = "t"
depends = ["build"]
run = "ctest --test-dir build/{{ env.CMAKE_BUILD_TYPE }} --output-on-failure"

[tasks.clean]
description = "Remove compiled targets and keep the CMake configuration"
alias = "c"
run = "cmake --build build/{{ env.CMAKE_BUILD_TYPE }} --target clean"
```

`CMAKE_BUILD_TYPE = { default = "Debug" }` defaults to a debug build in
`build/Debug/`. Setting `CMAKE_BUILD_TYPE=Release` targets `build/Release/`
instead, so switching build types keeps separate caches and binaries without
invalidating each other:

```sh
CMAKE_BUILD_TYPE=Release mise run test
```

Because `configure` tracks `build.ninja` and `compile_commands.json` and `build`
depends on `build.ninja` and `src/**/*`, mise skips reconfiguring when
`CMakeLists.txt` is unchanged and skips recompiling when sources under `src/`
are older than the built binary. For larger projects, expand `sources` to cover
subdirectories such as `**/CMakeLists.txt`, `cmake/**/*.cmake`, and
`include/**/*`.

For a runnable example, add `CMakeLists.txt` and `src/main.cpp` next to
`mise.toml`. `cmake_minimum_required` states the oldest CMake the project
supports; `[tools]` selects the version you build with:

```cmake [CMakeLists.txt]
cmake_minimum_required(VERSION 3.20)
project(app LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

add_executable(app src/main.cpp)

enable_testing()
add_test(NAME smoke COMMAND app)
```

```cpp [src/main.cpp]
#include <iostream>

int main() {
    std::cout << "Hello from CMake and Ninja\n";
}
```

Run the full build and test chain from the project root:

```sh
mise run test
```

`mise run test` installs CMake and Ninja if needed, configures `build/Debug/`,
compiles `build/Debug/app`, and runs CTest. Run `./build/Debug/app` directly to
check the binary, or `mise run clean` to remove compiled targets while keeping
the CMake cache. Add `build/` to `.gitignore`.

On Windows, Ninja picks up the MSVC compiler when run from a Visual Studio
Developer Command Prompt and writes `build/Debug/app.exe` (matching the
conditional output path above). If you drop `CMAKE_GENERATOR = "Ninja"` to use a
multi-configuration generator such as Visual Studio or Ninja Multi-Config, pass
`--config Debug` (or `Release`) to `cmake --build` and `ctest -C Debug`, and
update `configure.outputs` (for example to `build/CMakeCache.txt`) and
`build.outputs` to match that generator's layout. See
[CMake's command-line reference](https://cmake.org/cmake/help/latest/manual/cmake.1.html)
for generator options.

## Check and install system prerequisites {#system-prerequisites}

Declare checks in [`[doctor.checks]`](/configuration/project-diagnostics.html)
so teammates and CI can verify the host compiler and native libraries before
building. Pair them with [`[bootstrap.packages]`](/bootstrap/packages/) when you
also want mise to install missing OS packages on demand:

```toml [mise.toml]
[doctor.checks.compiler]
description = "A C++ compiler is available"
run = "command -v c++ >/dev/null || command -v g++ >/dev/null || command -v clang++ >/dev/null"
hint = "Install a C++ compiler with `mise bootstrap packages apply` on Linux, or `xcode-select --install` on macOS."
os = ["linux", "macos"]

[doctor.checks.openssl]
description = "OpenSSL development headers are discoverable"
run = """
if [ "$(uname -s)" = "Darwin" ] && command -v brew >/dev/null; then
  export PKG_CONFIG_PATH="$(brew --prefix openssl@3)/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
fi
pkg-config --exists openssl
"""
hint = "Run `mise bootstrap packages apply` to install pkg-config and OpenSSL development files."
os = ["linux", "macos"]

[bootstrap.packages]
"apt:build-essential" = "latest"
"dnf:gcc-c++" = "latest"
pkg-config = { names = { apt = "pkg-config", dnf = "pkgconf-pkg-config", brew = "pkgconf" } }
openssl = { names = { apt = "libssl-dev", dnf = "openssl-devel", brew = "openssl@3" } }
```

Check whether the current machine satisfies the project's requirements:

```sh
mise doctor project
```

To preview and install any missing system packages declared under
`[bootstrap.packages]`:

```sh
mise bootstrap packages status
mise bootstrap packages apply --dry-run
mise bootstrap packages apply
```

`mise doctor project` checks requirements on demand and does not install
packages on its own; `mise bootstrap packages apply` installs only the packages
whose manager applies to the host. On macOS, make sure Homebrew's `bin`
directory is on `PATH` (for example with `eval "$(/opt/homebrew/bin/brew shellenv)"`
on Apple Silicon) so `pkg-config` is found, and export
`PKG_CONFIG_PATH="$(brew --prefix openssl@3)/lib/pkgconfig"` (or
`OPENSSL_ROOT_DIR="$(brew --prefix openssl@3)"` for CMake's
`find_package(OpenSSL)`) because Homebrew's `openssl@3` formula is keg-only.
