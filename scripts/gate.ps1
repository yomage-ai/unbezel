$ErrorActionPreference = "Stop"

$previousTestThreads = $env:RUST_TEST_THREADS
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    if (-not $env:RUST_TEST_THREADS) { $env:RUST_TEST_THREADS = "2" }
    Write-Host "[1/4] Verifying USP models and Rust replay..." -ForegroundColor Cyan
    $python = if (Get-Command python -CommandType Application -ErrorAction SilentlyContinue) {
        "python"
    } else {
        "python3"
    }
    & $python scripts/verify-usp.py
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[2/4] Running cargo clippy..." -ForegroundColor Cyan
    cargo clippy --locked --workspace --all-targets -- -D warnings
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[3/4] Running cargo test (includes deterministic wire-size & zero-alloc gates)..." -ForegroundColor Cyan
    cargo test --locked --workspace
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[4/4] Running release performance gate..." -ForegroundColor Cyan
    cargo perf-gate
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "`nAll quality and performance gates PASSED." -ForegroundColor Green
} finally {
    $env:RUST_TEST_THREADS = $previousTestThreads
    Pop-Location
}
