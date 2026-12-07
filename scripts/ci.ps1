# Local CI for Windows. Run from the repo root in PowerShell.
$ErrorActionPreference = "Stop"
# Native commands (cargo) do not honour $ErrorActionPreference: their exit
# codes must be checked explicitly, or a failed check would be ignored and the
# script would print the success banner and exit 0.
Set-Location (Join-Path $PSScriptRoot "..")

Write-Host "==> cargo fmt --check"
cargo fmt --all -- --check
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> cargo clippy"
cargo clippy --all-targets -- -D warnings
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> cargo test"
cargo test --all
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> cargo build --release"
cargo build --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "OK: all CI checks passed."
