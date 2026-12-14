<#
.SYNOPSIS
  Turns the station logo into the icon texture source: square, 512x512, black background
  made transparent (luminance key, so the glow fades out smoothly). Uses Windows' own
  System.Drawing: nothing to install.
#>
param(
    [Parameter(Mandatory)] [string]$In,
    [Parameter(Mandatory)] [string]$Out,
    [int]$Size = 512
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$src = [System.Drawing.Bitmap]::FromFile((Resolve-Path $In))
try {
    $dst = New-Object System.Drawing.Bitmap $Size, $Size, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($dst)
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Black)
    $side = [Math]::Min($src.Width, $src.Height)
    $rect = New-Object System.Drawing.Rectangle ([int](($src.Width - $side) / 2)), ([int](($src.Height - $side) / 2)), $side, $side
    $g.DrawImage($src, (New-Object System.Drawing.Rectangle 0, 0, $Size, $Size), $rect, [System.Drawing.GraphicsUnit]::Pixel)
    $g.Dispose()
} finally { $src.Dispose() }

# Luminance key: alpha = brightest channel (stretched so mid-bright pixels are fully opaque),
# colour un-premultiplied so edges keep their hue instead of turning grey.
$r = New-Object System.Drawing.Rectangle 0, 0, $Size, $Size
$data = $dst.LockBits($r, [System.Drawing.Imaging.ImageLockMode]::ReadWrite, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$n = $data.Stride * $Size
$buf = New-Object byte[] $n
[System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $buf, 0, $n)
for ($i = 0; $i -lt $n; $i += 4) {
    $b = $buf[$i]; $gg = $buf[$i + 1]; $rr = $buf[$i + 2]
    $m = [Math]::Max($rr, [Math]::Max($gg, $b))
    $a = [Math]::Min(255, [int]($m * 1.6))
    if ($a -lt 8) { $buf[$i] = 0; $buf[$i + 1] = 0; $buf[$i + 2] = 0; $buf[$i + 3] = 0; continue }
    $k = 255.0 / $a
    $buf[$i] = [byte][Math]::Min(255, [int]($b * $k))
    $buf[$i + 1] = [byte][Math]::Min(255, [int]($gg * $k))
    $buf[$i + 2] = [byte][Math]::Min(255, [int]($rr * $k))
    $buf[$i + 3] = [byte]$a
}
[System.Runtime.InteropServices.Marshal]::Copy($buf, 0, $data.Scan0, $n)
$dst.UnlockBits($data)
New-Item -ItemType Directory -Force -Path (Split-Path $Out) | Out-Null
$dst.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$dst.Dispose()
Write-Host "icon source: $Out ($Size x $Size, transparent background)"
