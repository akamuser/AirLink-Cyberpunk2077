<#
.SYNOPSIS
  Builds the stripped "dist" binaries and packs the release zip into airlink\release\.
.EXAMPLE
  .\airlink\tools\make-release.ps1            # version from the workspace Cargo.toml
.EXAMPLE
  .\airlink\tools\make-release.ps1 -ModOnly   # test build: only AirLink-vX-mod.zip
#>
[CmdletBinding()]
param(
    [string]$Version,
    # Only the mod zip (test builds): skips the stand-alone programs and the full zip.
    [switch]$ModOnly
)

$ErrorActionPreference = 'Stop'
$repo = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$ws = Join-Path $repo 'airlink'
. (Join-Path $repo 'activate.ps1') | Out-Null

if (-not $Version) {
    $m = Select-String -Path (Join-Path $ws 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
    $Version = $m.Matches[0].Groups[1].Value
}

Push-Location $ws
# No local folder paths in the published binaries (panic messages embed source paths). The most specific
# prefix comes last: rustc applies the last one that matches.
# CARGO_ENCODED_RUSTFLAGS (0x1f-separated) because the project path may contain spaces.
$oldFlags = $env:CARGO_ENCODED_RUSTFLAGS
$reg = Join-Path $repo '.toolchain\cargo\registry\src'
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$repo=airlink" + [char]0x1f + "--remap-path-prefix=$reg=crates.io"
try {
    # -j 6 keeps the PC responsive (see the build-load note in the repo history).
    if (-not $ModOnly) {
        cargo build --profile dist -j 6 -p airlink-app --bin airlink --bin airlink-latency --bin airlink-debug
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    }
    cargo build --profile dist -j 6 -p airlink-asi --lib
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
} finally { Pop-Location; $env:CARGO_ENCODED_RUSTFLAGS = $oldFlags }

$name = "AirLink-v$Version"
$out = Join-Path $ws 'release'
$stage = Join-Path $out $name
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null

$bin = Join-Path $ws 'target\dist'
if (-not $ModOnly) { Copy-Item (Join-Path $bin 'airlink.exe') (Join-Path $stage 'AirLink.exe') }
# CET edition layout (HANDOFF 5b part 5), laid out like the game folder. AirLink.asi IS AirLink: it runs
# inside the game process, so no AirLink.exe goes into the game folder (the stand-alone AirLink.exe in
# the zip's root is for use without the game). Ultimate ASI Loader does not scan sub-folders.
$plug = Join-Path $stage 'cet\bin\x64\plugins'
New-Item -ItemType Directory -Force -Path $plug | Out-Null
Copy-Item (Join-Path $bin 'airlink_asi.dll') (Join-Path $plug 'AirLink.asi')
$lua = Join-Path $ws 'cet\AirLink'
if (Test-Path $lua) {
    $dst = Join-Path $plug 'cyber_engine_tweaks\mods\AirLink'
    New-Item -ItemType Directory -Force -Path $dst | Out-Null
    Copy-Item -Recurse (Join-Path $lua '*') $dst
}
# Licences: AirLink's own and every library compiled into the binaries, next to the mod's files and in
# the full package's root.
$tpl = Join-Path $stage 'THIRD-PARTY-LICENSES.txt'
python (Join-Path $PSScriptRoot 'third-party-licenses.py') $tpl
if ($LASTEXITCODE -ne 0) { throw 'writing THIRD-PARTY-LICENSES.txt failed' }
Copy-Item (Join-Path $repo 'LICENSE') (Join-Path $stage 'LICENSE.txt')
$modDir = Join-Path $plug 'cyber_engine_tweaks\mods\AirLink'
New-Item -ItemType Directory -Force -Path $modDir | Out-Null
Copy-Item $tpl $modDir
Copy-Item (Join-Path $stage 'LICENSE.txt') $modDir
# Radio-station icon (built by tools\build-icon-archive.ps1, committed): the game loads it from archive\pc\mod.
$icon = Join-Path $ws 'cet\archive\AirLink.archive'
if (Test-Path $icon) {
    $mod = Join-Path $stage 'cet\archive\pc\mod'
    New-Item -ItemType Directory -Force -Path $mod | Out-Null
    Copy-Item $icon (Join-Path $mod 'AirLink.archive')
}
if (-not $ModOnly) {
    Copy-Item (Join-Path $bin 'airlink-latency.exe') $stage
    Copy-Item (Join-Path $bin 'airlink-debug.exe') $stage
}
Copy-Item (Join-Path $ws 'tools\RELEASE-README.txt') (Join-Path $stage 'README.txt')

# The mod download (Nexus style): unzip into the game folder, nothing else to do. bin\, archive\ and fomod\.
# fomod\ is for Vortex: its FOMOD installer runs before the Cyberpunk extension, whose ASI installer
# refuses a zip with bin\x64\plugins\*.asi and anything outside bin\x64\plugins ("Too many files in ASI
# Mod!"). ModuleConfig.xml just copies bin\ and archive\, with no questions.
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
function Write-GameZip([string]$From, [string]$ZipPath) {
    # Forward slashes in the entry names, files only (Compress-Archive on Windows PowerShell writes
    # backslashes and folder entries, which some extractors and mod managers mishandle).
    if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
    $zf = [System.IO.Compression.ZipFile]::Open($ZipPath, 'Create')
    try {
        $root = (Resolve-Path $From).Path.TrimEnd('\') + '\'
        foreach ($f in Get-ChildItem -Recurse -File $From) {
            $entry = $f.FullName.Substring($root.Length).Replace('\', '/')
            [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zf, $f.FullName, $entry, 'Optimal')
        }
    } finally { $zf.Dispose() }
}
$drop = Join-Path $out "$name-mod"
if (Test-Path $drop) { Remove-Item -Recurse -Force $drop }
New-Item -ItemType Directory -Force -Path $drop | Out-Null
Copy-Item -Recurse (Join-Path $stage 'cet\*') $drop
Get-ChildItem -Recurse -File $drop -Include 'state.json', 'cmd.jsonl', 'game.json', 'prefs.json', '*.tmp' | Remove-Item -Force
$fomod = Join-Path $drop 'fomod'
New-Item -ItemType Directory -Force -Path $fomod | Out-Null
Copy-Item (Join-Path $PSScriptRoot 'fomod\ModuleConfig.xml') $fomod
$info = (Get-Content -Raw -Encoding UTF8 (Join-Path $PSScriptRoot 'fomod\info.xml')).Replace('@VERSION@', $Version)
[System.IO.File]::WriteAllText((Join-Path $fomod 'info.xml'), $info, (New-Object System.Text.UTF8Encoding $false))
$dropZip = Join-Path $out "$name-mod.zip"
Write-GameZip $drop $dropZip
Write-Host "Mod zip (unzip into the game folder; Vortex installs it through fomod\): $dropZip"
foreach ($old in @("$name-icon", "$name-icon.zip")) { $p = Join-Path $out $old; if (Test-Path $p) { Remove-Item -Recurse -Force $p } }

if ($ModOnly) { return }

$zip = Join-Path $out "$name.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
Write-Host "Release zip: $zip"
