# Build the Windows release package.
#
#   powershell -ExecutionPolicy Bypass -File packaging\windows\build.ps1
#
# The exe carries its icon and its Explorer "Properties" version block already: both are embedded
# at compile time by `crates/dbglass-app/build.rs` from `assets/logo.ico`, `assets/logo.rc` and
# `assets/DbGlass.manifest`, so nothing has to be copied next to the binary. The icons, locales and
# every other asset are `include_bytes!`-embedded too — `DbGlass.exe` is self-contained.
#
# The script resolves the repository root from its own location, so it can be run from anywhere.
# Requires a Rust MSVC toolchain (`rustup default stable-x86_64-pc-windows-msvc`) plus the Visual
# Studio Build Tools' C++ workload for `link.exe`.

$ErrorActionPreference = 'Stop'

$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)

# A GUI-launched shell often has no `~/.cargo/bin` on PATH.
$cargo = 'cargo'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $candidate = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    if (-not (Test-Path -LiteralPath $candidate)) {
        throw "cargo was not found on PATH and $candidate does not exist; install Rust from https://rustup.rs"
    }
    $cargo = $candidate
}

Push-Location $repo
try {
    & $cargo build --release -p dbglass-app
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }

    $exe = Join-Path $repo 'target\release\DbGlass.exe'
    if (-not (Test-Path -LiteralPath $exe)) {
        throw "the build reported success but $exe is missing"
    }

    # The version comes from the resource block `build.rs` embedded, i.e. Cargo's package version.
    $version = (Get-Item -LiteralPath $exe).VersionInfo.FileVersion
    if ([string]::IsNullOrWhiteSpace($version)) {
        $version = '0.0.0'
    }
    $name = "DbGlass-$version-windows-x64"
    $stage = Join-Path $repo "dist\$name"
    $zip = Join-Path $repo "dist\$name.zip"

    if (Test-Path -LiteralPath $stage) {
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
    if (Test-Path -LiteralPath $zip) {
        Remove-Item -LiteralPath $zip -Force
    }
    New-Item -ItemType Directory -Path $stage -Force | Out-Null

    Copy-Item -LiteralPath $exe -Destination $stage
    Copy-Item -LiteralPath (Join-Path $repo 'LICENSE') -Destination $stage
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip

    $size = [math]::Round((Get-Item -LiteralPath $zip).Length / 1MB, 1)
    Write-Host "packaged $zip ($size MB)"
}
finally {
    Pop-Location
}
