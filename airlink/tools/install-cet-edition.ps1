<#
.SYNOPSIS
  Installs (or removes) the AirLink CET edition into the Cyberpunk 2077 folder.
  Files (HANDOFF 5b part 5):
    bin\x64\plugins\AirLink.asi                            (AirLink itself: runs inside the game)
    bin\x64\plugins\cyber_engine_tweaks\mods\AirLink\*   (Lua mod)
    archive\pc\mod\AirLink.archive                         (radio-list icon)
  Plus one Windows Firewall rule (asks for administrator rights once): inbound for Cyberpunk2077.exe
  from the local network only, so the phone can reach AirPlay inside the game.
.PARAMETER GamePath
  The game folder (contains bin\x64\Cyberpunk2077.exe).
.PARAMETER Uninstall
  Remove the files above (your settings in %APPDATA%\AirLink stay).
.PARAMETER NoBuild
  Use the last build in airlink\release instead of building first.
.EXAMPLE
  .\install-cet-edition.ps1 -WhatIf
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [string]$GamePath = 'D:\SteamLibrary\steamapps\common\Cyberpunk 2077',
    [switch]$Uninstall,
    [switch]$NoBuild
)
$ErrorActionPreference = 'Stop'
$ws = Resolve-Path (Join-Path $PSScriptRoot '..')

$exe = Join-Path $GamePath 'bin\x64\Cyberpunk2077.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw "Cyberpunk 2077 not found in: $GamePath" }
$plugins = Join-Path $GamePath 'bin\x64\plugins'
$asi = Join-Path $plugins 'AirLink.asi'
# Older installs put AirLink.exe here; AirLink now runs inside the game, so this folder is removed.
$appDir = Join-Path $plugins 'AirLink'
$luaDir = Join-Path $plugins 'cyber_engine_tweaks\mods\AirLink'
$iconArchive = Join-Path $GamePath 'archive\pc\mod\AirLink.archive'
$fwName = 'AirLink (Cyberpunk 2077)'

# Runs one PowerShell command as administrator (one UAC prompt). Returns $true when it ran.
function Invoke-Elevated([string]$Command) {
    try {
        $p = Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -PassThru -WindowStyle Hidden `
            -ArgumentList @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', $Command)
        return $p.ExitCode -eq 0
    } catch {
        return $false
    }
}

foreach ($p in 'Cyberpunk2077', 'AirLink') {
    if (Get-Process -Name $p -ErrorAction SilentlyContinue) {
        throw "$p is running. Close it first (Windows cannot replace files in use)."
    }
}

if ($Uninstall) {
    if ((Get-NetFirewallRule -DisplayName $fwName -ErrorAction SilentlyContinue) -and $PSCmdlet.ShouldProcess($fwName, 'Remove firewall rule')) {
        if (Invoke-Elevated "Remove-NetFirewallRule -DisplayName '$fwName'") { Write-Host "Removed the firewall rule $fwName" }
        else { Write-Host "Could not remove the firewall rule '$fwName' (administrator rights refused)." -ForegroundColor Yellow }
    }
    foreach ($t in $asi, $appDir, $luaDir, $iconArchive) {
        if ((Test-Path -LiteralPath $t) -and $PSCmdlet.ShouldProcess($t, 'Remove')) {
            Remove-Item -LiteralPath $t -Recurse -Force
            Write-Host "Removed $t"
        }
    }
    Write-Host 'AirLink CET edition removed. Settings in %APPDATA%\AirLink were kept.'
    return
}

# CET must be installed (it brings the ASI loader that loads AirLink.asi).
$cet = Join-Path $plugins 'cyber_engine_tweaks.asi'
$loader = Join-Path $GamePath 'bin\x64\version.dll'
if (-not (Test-Path -LiteralPath $cet) -or -not (Test-Path -LiteralPath $loader)) {
    Write-Host 'Cyber Engine Tweaks (CET) is not installed. Get it from https://www.nexusmods.com/cyberpunk2077/mods/107' -ForegroundColor Red
    exit 1
}

if (-not $NoBuild) {
    & (Join-Path $PSScriptRoot 'make-release.ps1')
    if ($LASTEXITCODE -and $LASTEXITCODE -ne 0) { throw 'Building the release failed.' }
}
$stage = Get-ChildItem -Directory (Join-Path $ws 'release') -Filter 'AirLink-v*' | Where-Object { $_.Name -notlike '*-mod' } | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $stage) { throw 'No release build found in airlink\release. Run without -NoBuild.' }
$src = Join-Path $stage.FullName 'cet\bin\x64\plugins'
if (-not (Test-Path -LiteralPath (Join-Path $src 'AirLink.asi'))) { throw "The build has no AirLink.asi: $src" }

# The older RadioExt edition installed a "99.9 AirLink" station (clashes with Impulse 99.9).
# The CET edition adds its own list entry, so move that station out of RadioExt's radios folder
# (backups outside "radios", or RadioExt would load them as stations).
$oldStation = Join-Path $plugins 'cyber_engine_tweaks\mods\radioExt\radios\AirLink'
if ((Test-Path -LiteralPath $oldStation) -and $PSCmdlet.ShouldProcess($oldStation, 'Move the old RadioExt AirLink station to a backup')) {
    $bk = Join-Path $plugins ('cyber_engine_tweaks\mods\radioExt\airlink-backups\AirLink-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
    New-Item -ItemType Directory -Force -Path (Split-Path $bk) | Out-Null
    Move-Item -LiteralPath $oldStation -Destination $bk
    Write-Host "Moved the old RadioExt station (99.9 AirLink) to $bk" -ForegroundColor Yellow
}

if ($PSCmdlet.ShouldProcess($plugins, "Install AirLink CET edition from $($stage.Name)")) {
    Copy-Item -LiteralPath (Join-Path $src 'AirLink.asi') -Destination $asi -Force
    if (Test-Path -LiteralPath $appDir) {
        Remove-Item -LiteralPath $appDir -Recurse -Force
        Write-Host "Removed the old separate AirLink.exe ($appDir): AirLink now runs inside the game."
    }
    $srcLua = Join-Path $src 'cyber_engine_tweaks\mods\AirLink'
    if (Test-Path -LiteralPath $srcLua) {
        New-Item -ItemType Directory -Force -Path $luaDir | Out-Null
        # Keep the runtime files (state.json etc.) out of the copy; they are AirLink's.
        Copy-Item -Path (Join-Path $srcLua '*') -Destination $luaDir -Recurse -Force
    } else {
        Write-Host 'Note: this build has no Lua mod yet (HANDOFF 5b part 4).' -ForegroundColor Yellow
    }
    $srcIcon = Join-Path $stage.FullName 'cet\archive\pc\mod\AirLink.archive'
    if (Test-Path -LiteralPath $srcIcon) {
        New-Item -ItemType Directory -Force -Path (Split-Path $iconArchive) | Out-Null
        Copy-Item -LiteralPath $srcIcon -Destination $iconArchive -Force
    }
    Write-Host ''
    # AirPlay inside the game: the game process must be allowed to accept the phone's connection.
    if (-not (Get-NetFirewallRule -DisplayName $fwName -ErrorAction SilentlyContinue)) {
        Write-Host 'Adding a Windows Firewall rule so your phone can reach AirLink inside the game (administrator prompt)...'
        $g = $exe.Replace("'", "''")
        $ok = Invoke-Elevated ("New-NetFirewallRule -DisplayName '$fwName' -Direction Inbound -Program '$g' " +
            "-Profile Private,Public -RemoteAddress LocalSubnet -Action Allow | Out-Null")
        if ($ok) { Write-Host "Firewall rule added: $fwName (local network only)." -ForegroundColor Green }
        else {
            Write-Host 'The firewall rule was not added (administrator rights refused). Phones may not find AirLink.' -ForegroundColor Yellow
            Write-Host 'Run this installer again and accept the prompt, or allow Cyberpunk2077.exe in Windows Firewall.' -ForegroundColor Yellow
        }
    }
    Write-Host ''
    Write-Host "Installed AirLink $($stage.Name) into $plugins" -ForegroundColor Green
    Write-Host 'Start the game normally. AirLink runs inside the game (no separate program, no tray icon) and ends with it.'
    Write-Host 'Settings, lyrics and logs stay in %APPDATA%\AirLink.'
    Write-Host 'In CET (overlay key) -> Bindings: bind the AirLink menu and the tune keys.'
}
