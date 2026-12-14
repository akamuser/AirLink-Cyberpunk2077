# Rust toolchain for this project. Usage:  . .\activate.ps1
# Uses the project-local toolchain in .toolchain\ when it exists (like a Python venv); otherwise the
# Rust you installed with rustup (https://rustup.rs) is used as is.
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$local = Join-Path $root '.toolchain\cargo'
if (Test-Path -LiteralPath $local) {
    $env:RUSTUP_HOME = Join-Path $root '.toolchain\rustup'
    $env:CARGO_HOME  = $local
    $bin = Join-Path $env:CARGO_HOME 'bin'
    if (-not ($env:Path -split ';' | Where-Object { $_ -eq $bin })) { $env:Path = "$bin;$env:Path" }
}
# GitHub CLI, also project-local when present; its login lives in .toolchain\gh\config (git-ignored).
$ghBin = Join-Path $root '.toolchain\gh\bin'
if (Test-Path -LiteralPath $ghBin) {
    $env:GH_CONFIG_DIR = Join-Path $root '.toolchain\gh\config'
    if (-not ($env:Path -split ';' | Where-Object { $_ -eq $ghBin })) { $env:Path = "$ghBin;$env:Path" }
}
Write-Host "Rust toolchain: $(rustc --version)"
