<#
.SYNOPSIS
  Rebuilds airlink\cet\archive\AirLink.archive (the radio-station icon) from airlink\cet\art\airlink.png.
  Contract with the CET mod (airlink_radio.lua): inkatlas base\gameplay\gui\airlink\airlink_icon.inkatlas,
  part "airlink", texture base\gameplay\gui\airlink\airlink_icon.xbm.

  Needs the project-local WolvenKit CLI in .toolchain\wolvenkit (9.1.1, .NET 10 runtime) and the game
  (read only): the game's own radio-icon texture and atlas are used as templates so the UI texture
  settings (TEXG_Generic_UI, TCM_QualityColor, gamma, no mips) and the atlas layout match vanilla.
  Nothing from the game is committed; templates are extracted to a temp folder on each build.
#>
[CmdletBinding()]
param(
    [string]$GamePath = 'D:\SteamLibrary\steamapps\common\Cyberpunk 2077',
    [int]$Size = 512
)
$ErrorActionPreference = 'Stop'
$repo = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$wk = Join-Path $repo '.toolchain\wolvenkit\WolvenKit.CLI.exe'
if (-not (Test-Path $wk)) { throw "WolvenKit CLI not found: $wk (download WolvenKit.Console 9.1.1 into .toolchain\wolvenkit)" }
$png = Join-Path $repo 'airlink\cet\art\airlink.png'
$outArchive = Join-Path $repo 'airlink\cet\archive\AirLink.archive'

$work = Join-Path ([IO.Path]::GetTempPath()) ("airlink-icon-" + [guid]::NewGuid().ToString('N'))
$rel = 'base\gameplay\gui\airlink'
function Invoke-WK { & $wk @args -v Minimal; if ($LASTEXITCODE -ne 0) { throw "WolvenKit failed: $args" } }
try {
    foreach ($d in 'vanilla', 'json', 'out', "pack\$rel") { New-Item -ItemType Directory -Force -Path (Join-Path $work $d) | Out-Null }
    # 1. Templates from the game (read only).
    $content = Join-Path $GamePath 'archive\pc\content\basegame_1_engine.archive'
    Invoke-WK extract $content -o "$work\vanilla" -r '(?i)radiostations_icons\.(inkatlas|xbm)$'
    $vdir = Join-Path $work 'vanilla\base\gameplay\gui\common\icons'

    # 2. Source image: square, $Size px, black made transparent.
    & (Join-Path $PSScriptRoot 'prepare-icon.ps1') -In $png -Out "$work\raw\$rel\airlink_icon.png" -Size $Size

    # 3. Texture: vanilla UI texture as the setup template, our pixels imported into it.
    New-Item -ItemType Directory -Force -Path "$work\pack\$rel" | Out-Null
    Copy-Item "$vdir\radiostations_icons.xbm" "$work\pack\$rel\airlink_icon.xbm"
    # WolvenKit 9.1.1 returns a non-zero code here even on success (its "No buffers found to
    # rebuild" notice), so check the result: the texture must no longer be the template.
    $tplSize = (Get-Item "$work\pack\$rel\airlink_icon.xbm").Length
    & $wk import "$work\raw" -k -o "$work\pack" -v Minimal | Out-Host
    if ((Get-Item "$work\pack\$rel\airlink_icon.xbm").Length -eq $tplSize) { throw 'Importing the icon texture failed (the texture is unchanged).' }

    # 4. Atlas: vanilla layout, every resolution slot -> our texture, one part "airlink" (whole image).
    Invoke-WK convert serialize "$vdir\radiostations_icons.inkatlas" -o "$work\json"
    $j = Get-Content -Raw "$work\json\radiostations_icons.inkatlas.json" | ConvertFrom-Json
    foreach ($slot in $j.Data.RootChunk.slots.Elements) {
        $slot.texture.DepotPath.'$value' = "$rel\airlink_icon.xbm"
        $part = $slot.parts[0]
        $part.partName.'$value' = 'airlink'
        $uv = $part.clippingRectInUVCoords
        $uv.Left = 0.0; $uv.Top = 0.0; $uv.Right = 1.0; $uv.Bottom = 1.0
        $slot.parts = @($part)
    }
    $j.Header.ArchiveFileName = "$rel\airlink_icon.inkatlas"
    $j | ConvertTo-Json -Depth 64 | Set-Content -Encoding UTF8 "$work\json\airlink_icon.inkatlas.json"
    Invoke-WK convert deserialize "$work\json\airlink_icon.inkatlas.json" -o "$work\pack\$rel"

    # 5. Pack and check.
    Invoke-WK pack "$work\pack" -o "$work\out"
    $built = Get-ChildItem "$work\out\*.archive" | Select-Object -First 1
    $list = & $wk archive $built.FullName -l
    foreach ($f in "$rel\airlink_icon.xbm", "$rel\airlink_icon.inkatlas") {
        if (-not ($list -match [regex]::Escape($f))) { throw "The archive is missing $f" }
    }
    New-Item -ItemType Directory -Force -Path (Split-Path $outArchive) | Out-Null
    Copy-Item $built.FullName $outArchive -Force
    Write-Host "Built $outArchive ($([int]((Get-Item $outArchive).Length / 1KB)) KB)" -ForegroundColor Green
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
