param(
    [switch]$SkipWsl,
    [switch]$IncludeDesktop
)

$ErrorActionPreference = "Stop"
Set-Location (Split-Path $PSScriptRoot -Parent)

Write-Host "== Building Windows release binaries (-j 2) =="
cargo build --release --workspace -j 2
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$winProfiles = @("core", "web", "stealth")
if ($IncludeDesktop) { $winProfiles += @("desktop", "vision", "detect", "stress") }

foreach ($p in $winProfiles) {
    Write-Host "== Win11 cua-bench $p =="
    & .\target\release\cua-bench.exe $p
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

if (-not $SkipWsl) {
    Write-Host "== WSL2 Ubuntu build + benches (-j 2) =="
    $wslCmd = 'set -e; export PATH="$HOME/.cargo/bin:$PATH"; export CARGO_TARGET_DIR=/tmp/cua-mcp-wsl-target; cd /mnt/d/cua-mcp; cargo build --release --bin cua-mcp --bin cua-bench -j 2; /tmp/cua-mcp-wsl-target/release/cua-bench core; /tmp/cua-mcp-wsl-target/release/cua-bench web; /tmp/cua-mcp-wsl-target/release/cua-bench stealth; /tmp/cua-mcp-wsl-target/release/cua-bench stress'
    wsl -d Ubuntu -- bash -lc $wslCmd
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

Write-Host "== All profiles passed =="
