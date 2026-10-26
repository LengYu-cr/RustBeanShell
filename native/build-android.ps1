# Cross-compile librbsh.so into app/src/main/jniLibs/<abi>/
# Usage: powershell -ExecutionPolicy Bypass -File native\build-android.ps1

$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot
$crate = Join-Path $root "native\rbsh"
$jniLibs = Join-Path $root "app\src\main\jniLibs"

$ndk = Join-Path $env:LOCALAPPDATA "Android\Sdk\ndk\27.2.12479018"
if (-not (Test-Path $ndk)) { throw "NDK not found: $ndk" }
$bin = Join-Path $ndk "toolchains\llvm\prebuilt\windows-x86_64\bin"

$env:PATH = "$env:USERPROFILE\.cargo\bin;C:\mingw64\bin;$env:PATH"
# No MSVC on this machine, use the mingw host toolchain for build scripts / proc-macros.
$env:RUSTUP_TOOLCHAIN = "stable-x86_64-pc-windows-gnu"

$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = Join-Path $bin "aarch64-linux-android28-clang.cmd"
$env:CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER = Join-Path $bin "x86_64-linux-android28-clang.cmd"
$env:CC_aarch64_linux_android = $env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER
$env:CC_x86_64_linux_android = $env:CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER

$targets = @(
    @{ Triple = "aarch64-linux-android"; Abi = "arm64-v8a" },
    @{ Triple = "x86_64-linux-android"; Abi = "x86_64" }
)

Push-Location $crate
try {
    foreach ($t in $targets) {
        Write-Host "==> cargo build --release --target $($t.Triple)" -ForegroundColor Cyan
        & cargo build --release --target $($t.Triple)
        if ($LASTEXITCODE -ne 0) { throw "build failed: $($t.Triple)" }

        $src = Join-Path $crate "target\$($t.Triple)\release\librbsh.so"
        $dstDir = Join-Path $jniLibs $t.Abi
        New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
        Copy-Item $src (Join-Path $dstDir "librbsh.so") -Force
        Write-Host "    -> $(Join-Path $dstDir 'librbsh.so')" -ForegroundColor Green
    }
}
finally {
    Pop-Location
}

Write-Host "done" -ForegroundColor Green
