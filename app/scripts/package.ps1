# Builds WikiHelp's per-user installer (NSIS, no admin rights) for sharing.
#
#   powershell -ExecutionPolicy Bypass -File app\scripts\package.ps1
#
# - Release build in its own target folder (target\package), so these flags never touch the
#   development build cache.
# - The C runtime is linked in statically (Rust code, every cc-built dependency, and
#   whisper.cpp's CMake build), so no VC++ redistributable is needed: installing it would take
#   admin rights, which a per-user install must not need.
# - whisper.cpp is built for generic x86-64 with AVX2 (any PC from about 2013 on), not tuned to
#   this machine (GGML_NATIVE=OFF).
# - vulkan-1.dll and Piper are not shipped: the voice crate loads Vulkan from System32 when it is
#   there, and Piper is downloaded on first use.
#
# Needs: the Tauri CLI (cargo install tauri-cli --version "^2" --locked), and what any build of
# WikiHelp needs (CLAUDE.md, "Commands"): the Vulkan SDK, LLVM, CMake and Ninja. NSIS itself is
# fetched by the Tauri bundler on first use.
#
# Output: target\package\x86_64-pc-windows-msvc\release\bundle\nsis\WikiHelp_<version>_x64-setup.exe
# Then the script lists the DLLs the bundled exe imports and fails if vulkan-1.dll or a VC++
# redistributable DLL (VCRUNTIME140.dll, MSVCP140.dll and the like) is among them, or if it
# can't read them. The variables it sets are put back as they were when it ends.

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$app = Join-Path $root "app\src-tauri"
$target = "x86_64-pc-windows-msvc"
$targetDir = Join-Path $root "target\package"

# Every variable set below, restored when the script ends (run with .\ it shares the caller's
# session, which must not keep RUSTFLAGS and the rest).
$names = @(
    "Path", "VULKAN_SDK", "CARGO_TARGET_DIR", "RUSTFLAGS",
    "CMAKE_POLICY_DEFAULT_CMP0091", "CMAKE_MSVC_RUNTIME_LIBRARY",
    "GGML_NATIVE", "GGML_SSE42", "GGML_AVX", "GGML_AVX2", "GGML_FMA", "GGML_F16C", "GGML_BMI2",
    "GGML_AVX512"
)
$saved = @{}
foreach ($name in $names) {
    $saved[$name] = [Environment]::GetEnvironmentVariable($name, "Process")
}

try {
    # A shell started before the Vulkan SDK was installed: take its variables from the registry.
    if (-not $env:VULKAN_SDK) {
        $env:VULKAN_SDK = [Environment]::GetEnvironmentVariable("VULKAN_SDK", "Machine")
    }
    if (-not $env:VULKAN_SDK) {
        throw "VULKAN_SDK is not set; install the Vulkan SDK (see CLAUDE.md)."
    }
    $env:Path = "$env:VULKAN_SDK\Bin;" + [Environment]::GetEnvironmentVariable("Path", "Machine") +
        ";" + [Environment]::GetEnvironmentVariable("Path", "User")

    # Own target folder: the flags below would otherwise invalidate everyone's dev cache.
    $env:CARGO_TARGET_DIR = $targetDir

    # Static C runtime. With an explicit --target, RUSTFLAGS reach only what is built for the
    # target (not build scripts or proc macros), and the cc crate sees crt-static and compiles
    # with /MT.
    $env:RUSTFLAGS = "-C target-feature=+crt-static"
    # whisper.cpp's CMake build: whisper-rs-sys passes every CMAKE_* and GGML_* variable on as a
    # -D define. Its top-level cmake_minimum_required (3.5) leaves policy CMP0091 off, which
    # would keep /MD in the default flags; with it on, CMAKE_MSVC_RUNTIME_LIBRARY picks /MT.
    $env:CMAKE_POLICY_DEFAULT_CMP0091 = "NEW"
    $env:CMAKE_MSVC_RUNTIME_LIBRARY = "MultiThreaded"

    # Generic x86-64 with AVX2 (and the FMA/F16C/BMI2 that come with it), no AVX-512.
    $env:GGML_NATIVE = "OFF"
    $env:GGML_SSE42 = "ON"
    $env:GGML_AVX = "ON"
    $env:GGML_AVX2 = "ON"
    $env:GGML_FMA = "ON"
    $env:GGML_F16C = "ON"
    $env:GGML_BMI2 = "ON"
    $env:GGML_AVX512 = "OFF"

    Push-Location $app
    # Cargo and the bundler report progress on stderr; with the output redirected, Windows
    # PowerShell would turn each line into an error and stop. Their exit code is what counts.
    $ErrorActionPreference = "Continue"
    try {
        cargo tauri build --target $target --bundles nsis
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = "Stop"
        Pop-Location
    }
    if ($code -ne 0) { throw "cargo tauri build failed ($code)" }
} finally {
    foreach ($name in $names) {
        [Environment]::SetEnvironmentVariable($name, $saved[$name], "Process")
    }
}

$release = Join-Path $targetDir "$target\release"
$exe = Join-Path $release "wikihelp.exe"
if (-not (Test-Path $exe)) { throw "The built exe is missing: $exe" }
$installer = Get-ChildItem (Join-Path $release "bundle\nsis\*-setup.exe") |
    Sort-Object LastWriteTime | Select-Object -Last 1
if (-not $installer) { throw "No installer found under $release\bundle\nsis" }

# The DLLs the exe imports: dumpbin from Visual Studio, else llvm-readobj from LLVM.
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$dumpbin = $null
if (Test-Path $vswhere) {
    $dumpbin = & $vswhere -latest -products * -find "VC\Tools\MSVC\**\bin\Hostx64\x64\dumpbin.exe" |
        Select-Object -First 1
}
if ($dumpbin) {
    $listing = & $dumpbin /nologo /dependents $exe
    if ($LASTEXITCODE -ne 0) { throw "dumpbin failed ($LASTEXITCODE)" }
    $imports = $listing | Where-Object { $_ -match "^\s+\S+\.dll\s*$" } | ForEach-Object { $_.Trim() }
} else {
    $readobj = "$env:ProgramFiles\LLVM\bin\llvm-readobj.exe"
    if (-not (Test-Path $readobj)) { throw "Neither dumpbin nor llvm-readobj was found." }
    $listing = & $readobj --coff-imports $exe
    if ($LASTEXITCODE -ne 0) { throw "llvm-readobj failed ($LASTEXITCODE)" }
    $imports = $listing | Select-String "Name: (\S+\.dll)" |
        ForEach-Object { $_.Matches[0].Groups[1].Value }
}
# An exe imports kernel32.dll at least: an empty list means the check didn't run.
if (-not $imports) { throw "Couldn't read the exe's imports; nothing was checked." }

Write-Host ""
Write-Host "wikihelp.exe imports:"
$imports | Sort-Object -Unique | ForEach-Object { Write-Host "  $_" }
# The VC++ redistributable's DLLs must not be needed, nor the Vulkan loader. The
# api-ms-win-crt-* names are the Universal CRT's API sets, which resolve to ucrtbase.dll, part of
# Windows 10 and 11 (Microsoft's own import libraries refer to them).
$unwanted = $imports | Where-Object {
    $_ -match "^(vulkan-1|vcruntime140\w*|msvcp140\w*|vcomp140\w*|concrt140|vccorlib140|msvcr\d+)\.dll$"
}
if ($unwanted) {
    throw "The exe must not import: $($unwanted -join ', ')"
}
Write-Host "No vulkan-1.dll and no VC++ redistributable DLLs (vcruntime140, msvcp140, vcomp140,"
Write-Host "concrt140, vccorlib140): the C/C++ runtime is linked in. api-ms-win-crt-* is the"
Write-Host "Universal CRT, part of Windows 10/11."
Write-Host ""
Write-Host ("Installer: {0} ({1:N1} MB)" -f $installer.FullName, ($installer.Length / 1MB))
