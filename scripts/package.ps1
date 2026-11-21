# Packages the native Optimus desktop app as a portable ZIP under dist/.
param(
    [string]$Configuration = "release"
)

$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot
$cargoToml = Get-Content (Join-Path $root "Cargo.toml") -Raw
$versionMatch = [regex]::Match(
    $cargoToml,
    '(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"'
)
if (-not $versionMatch.Success) {
    throw "Could not read the workspace version from Cargo.toml"
}
$version = $versionMatch.Groups[1].Value

$arch = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    "X64" { "x86_64" }
    "Arm64" { "aarch64" }
    "X86" { "i686" }
    default { "unknown" }
}

$binary = Join-Path $root "target\$Configuration\optimus.exe"
if (-not (Test-Path $binary)) {
    throw "Missing $binary. Run: cargo build -p optimus-gpui --$Configuration"
}

$name = "Optimus-$version-windows-$arch"
$stage = Join-Path $root "dist\$name"
if (Test-Path $stage) {
    Remove-Item -Recurse -Force $stage
}
New-Item -ItemType Directory -Path $stage -Force | Out-Null

Copy-Item $binary (Join-Path $stage "optimus.exe")
Copy-Item (Join-Path $root "README.md") $stage
Copy-Item (Join-Path $root "optimus.toml") (Join-Path $stage "optimus.toml")

$notes = @"
# Optimus $version (windows-$arch)

Portable build. Run ``optimus.exe`` to start the native app, or
``optimus.exe <file.pdf>`` to open a document directly.

Configuration resolves in this order:

1. ``optimus.toml`` in the working directory or in ``%APPDATA%\Optimus\``
2. ``OPTIMUS_LLM_*`` environment variables
3. ``%APPDATA%\Optimus\cache\config.json`` (saved from the in-app Settings screen)

``optimus.exe --self-test <file.pdf>`` runs the full pipeline headlessly.
"@
Set-Content -Path (Join-Path $stage "README-PORTABLE.md") -Value $notes -Encoding UTF8

$zip = Join-Path $root "dist\$name.zip"
if (Test-Path $zip) {
    Remove-Item -Force $zip
}
Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zip
Write-Output "Packaged $zip"
