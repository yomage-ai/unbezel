$ErrorActionPreference = "Stop"

$previousTestThreads = $env:RUST_TEST_THREADS
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    Write-Host "[1/4] Verifying USP models and Rust replay..." -ForegroundColor Cyan
    $python = if (Get-Command python -CommandType Application -ErrorAction SilentlyContinue) {
        "python"
    } else {
        "python3"
    }
    & $python scripts/fmt_check.py
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    & $python scripts/verify-usp.py --replays-only
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[2/4] Running cargo clippy..." -ForegroundColor Cyan
    cargo clippy --locked --workspace --all-targets -- -D warnings
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[3/4] Running cargo test (includes deterministic wire-size & zero-alloc gates)..." -ForegroundColor Cyan
    if ($env:UNBEZEL_GATE_SERIAL_TESTS -or $env:CI) {
        if (-not $env:RUST_TEST_THREADS) { $env:RUST_TEST_THREADS = "2" }
        cargo test --locked --workspace
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } elseif (Get-Command cargo-nextest -CommandType Application -ErrorAction SilentlyContinue) {
        cargo nextest run --locked --workspace --profile gate
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        if (-not $env:RUST_TEST_THREADS) { $env:RUST_TEST_THREADS = "2" }
        cargo test --locked --workspace --doc
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } else {
        & $python scripts/run_workspace_tests.py
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    Write-Host "[4/4] Running release performance gate..." -ForegroundColor Cyan
    if (-not $env:RUST_TEST_THREADS) { $env:RUST_TEST_THREADS = "2" }
    cargo perf-gate
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "`nAll quality and performance gates PASSED." -ForegroundColor Green

    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "target" }
    $warnGib = 25
    if ($env:UNBEZEL_TARGET_WARN_GIB -and [int]::TryParse($env:UNBEZEL_TARGET_WARN_GIB, [ref]$warnGib)) {
        # Parsed custom threshold
    }
    if ($warnGib -gt 0 -and (Test-Path -LiteralPath $targetDir -PathType Container)) {
        try {
            $stampFile = Join-Path $targetDir ".last-size-check"
            $checkSize = $env:UNBEZEL_CHECK_TARGET_SIZE -eq "1"
            if (-not $checkSize) {
                if (-not (Test-Path -LiteralPath $stampFile -PathType Leaf)) {
                    $checkSize = $true
                } else {
                    $age = [DateTime]::UtcNow - (Get-Item -LiteralPath $stampFile).LastWriteTimeUtc
                    if ($age.TotalHours -ge 24) { $checkSize = $true }
                }
            }
            if ($checkSize) {
                $bytes = (Get-ChildItem -LiteralPath $targetDir -Recurse -File -Force -ErrorAction SilentlyContinue | Measure-Object -Property Length -Sum).Sum
                Set-Content -LiteralPath $stampFile -Value "" -ErrorAction SilentlyContinue
                if ($bytes -and $bytes -gt ($warnGib * 1GB)) {
                    $gib = [math]::Ceiling($bytes / 1GB)
                    Write-Host "`nWarning: $targetDir is ~${gib} GiB (threshold: ${warnGib} GiB)." -ForegroundColor Yellow
                    Write-Host "  Reset dev profile: cargo clean --profile dev" -ForegroundColor Yellow
                    Write-Host "  Or clean all:      cargo clean" -ForegroundColor Yellow
                }
            }
        } catch {
            # Non-blocking warning only
        }
    }
} finally {
    $env:RUST_TEST_THREADS = $previousTestThreads
    Pop-Location
}
