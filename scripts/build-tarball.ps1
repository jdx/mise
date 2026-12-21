Set-StrictMode -Version Latest
#Set-PSDebug -Trace 1

$Target = $args[0]
$Version = ./scripts/get-version.ps1
$BaseName = "mise-v$Version-$Env:OS-$Env:ARCH"

# Keep this list in sync with scripts/build-tarball.sh. `--no-default-features`
# matters: the default set turns on `native-tls`, and without disabling it the
# binary carries a second TLS stack (native-tls + schannel) next to the rustls
# one we actually use.
#
# There is no `openssl/vendored`: it was needed when mise linked git2/libgit2
# (removed in 3463ef185, which moved to the pure-Rust gix), and the release
# feature set uses rustls, so OpenSSL is not in the dependency graph at all.
#
# `nix` is left out on purpose: the Nix backend only runs on Linux and macOS,
# and the feature would only compile mise-pkg's evaluator for nothing here.
$Features = "rustls-native-roots,self_update,vfox/vendored-lua"

# The serious profile sets `panic = "abort"`, which Windows cannot use. Lua
# raises errors with longjmp, and mlua deliberately longjmps across its
# `extern "C-unwind"` callback trampolines. MSVC implements longjmp as an SEH
# unwind, so under panic=abort those frames abort the process with "panic in a
# function that cannot unwind" whenever a vfox plugin hits a Lua error.
# On Unix, longjmp does not unwind, so the other targets keep panic=abort.
$Env:CARGO_PROFILE_SERIOUS_PANIC = "unwind"

# Fat LTO optimizes the whole program as one LLVM module on one thread, and on
# the 4-vCPU/16 GB windows-latest runner that link ran from ~65 minutes to past
# the 150-minute job timeout depending on memory pressure. Thin LTO keeps most
# of the cross-crate inlining while optimizing in parallel with far less
# memory. Machines with plenty of RAM (the self-hosted Windows runner has 64 GB)
# build with the serious profile's default fat LTO like the other platforms. An
# explicit CARGO_PROFILE_SERIOUS_LTO always wins.
$MemoryGB = (Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB
if (-not $Env:CARGO_PROFILE_SERIOUS_LTO -and $MemoryGB -lt 48) {
    $Env:CARGO_PROFILE_SERIOUS_LTO = "thin"
}
Write-Host ("LTO: {0} ({1:N0} GB RAM)" -f $(if ($Env:CARGO_PROFILE_SERIOUS_LTO) { $Env:CARGO_PROFILE_SERIOUS_LTO } else { "fat (profile default)" }), $MemoryGB)

# PowerShell keeps going after a failed native command, and packaging below would
# then zip whatever an earlier build left in target/.
cargo build --profile=serious --ignore-rust-version --no-default-features --features "$Features" --target "$Target"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo build --profile=serious -p mise-shim --target "$Target"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
mkdir -p dist/mise/bin
cp "target/$Target/serious/mise.exe" dist/mise/bin/mise.exe
cp "target/$Target/serious/mise-shim.exe" dist/mise/bin/mise-shim.exe
# The linker can drop the version tag that `mise doctor` looks for; refuse to ship a shim without it.
$ShimText = [System.Text.Encoding]::Latin1.GetString([System.IO.File]::ReadAllBytes("dist/mise/bin/mise-shim.exe"))
if (-not $ShimText.Contains("mise-shim-version:")) {
    Write-Error "mise-shim.exe has no mise-shim-version tag"
    exit 1
}
# The binaries must link the C runtime statically. A vcruntime140.dll import makes them fail to
# start (0xC0000135, no message) on Windows Server Core, which has no VC++ redistributable.
foreach ($Exe in @("mise.exe", "mise-shim.exe")) {
    $ExeText = [System.Text.Encoding]::Latin1.GetString([System.IO.File]::ReadAllBytes("dist/mise/bin/$Exe"))
    if ($ExeText -match "(?i)vcruntime140") {
        Write-Error "$Exe imports vcruntime140.dll; the C runtime must be linked statically"
        exit 1
    }
}
cp README.md dist/mise/README.md
cp LICENSE dist/mise/LICENSE
Set-Location dist
7z a -tzip "$BaseName.zip" mise
Set-Location ..
7z l "dist/$BaseName.zip"
