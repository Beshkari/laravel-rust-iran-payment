# Requires PowerShell 7, Rust 1.99, cargo-audit, and PostgreSQL or Docker.
[CmdletBinding()]
param(
    [string]$PostgresUrl,
    [switch]$Offline,
    [string]$AuditExecutable,
    [switch]$AdvisoryCacheOnly
)

$ErrorActionPreference = 'Stop'
$repository = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$previousBackend = $env:IRAN_PAYMENT_TEST_BACKEND
$previousPostgresUrl = $env:IRAN_PAYMENT_TEST_POSTGRES_URL
$previousRustdocFlags = $env:RUSTDOCFLAGS
$container = $null
$containerLabel = [Guid]::NewGuid().ToString('N')

function Invoke-Check {
    param([string]$Name, [string]$Program, [string[]]$Arguments)
    Write-Host "[RUN] $Name"
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Name failed with exit code $LASTEXITCODE"
    }
    Write-Host "[PASS] $Name"
}

function Invoke-CargoCheck {
    param([string]$Name, [string]$Subcommand, [string[]]$Arguments)
    $command = @($Subcommand, '--locked')
    if ($Offline) { $command += '--offline' }
    $command += $Arguments
    Invoke-Check $Name 'cargo' $command
}

function Start-TestPostgres {
    $script:container = "iran-payment-validation-$containerLabel"
    & docker run --rm -d --name $container --label "iran-payment-validation=$containerLabel" -e POSTGRES_DB=iran_payment_test -e POSTGRES_HOST_AUTH_METHOD=trust -p '127.0.0.1::5432' postgres:17-alpine | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'PostgreSQL container startup failed' }

    $isReady = $false
    for ($attempt = 0; $attempt -lt 30; $attempt++) {
        & docker exec $container pg_isready -h 127.0.0.1 -U postgres -d iran_payment_test | Out-Null
        if ($LASTEXITCODE -eq 0) { $isReady = $true; break }
        Start-Sleep -Seconds 2
    }
    if (!$isReady) { throw 'PostgreSQL container did not become ready' }

    $address = & docker port $container 5432/tcp
    if ($LASTEXITCODE -ne 0 -or $address -notmatch '^127\.0\.0\.1:(\d+)$') {
        throw 'Failed to identify the test PostgreSQL port'
    }
    return "postgresql://postgres@127.0.0.1:$($Matches[1])/iran_payment_test?sslmode=disable"
}

Push-Location -LiteralPath $repository
try {
    Invoke-Check 'rustfmt' 'cargo' @('fmt', '--all', '--', '--check')
    Invoke-CargoCheck 'Strict Clippy' 'clippy' @('--all-targets', '--all-features', '--', '-D', 'warnings')

    $env:IRAN_PAYMENT_TEST_BACKEND = 'sqlite'
    Remove-Item Env:IRAN_PAYMENT_TEST_POSTGRES_URL -ErrorAction SilentlyContinue
    Invoke-CargoCheck 'SQLite all-feature suite' 'test' @('--all-features')
    Invoke-CargoCheck 'Standalone core' 'test' @('--no-default-features')
    foreach ($provider in @('zarinpal', 'vandar', 'irandargah', 'zibal', 'aghayepardakht', 'payping', 'sepal', 'idpay', 'dorsa', 'soap')) {
        Invoke-CargoCheck "Standalone $provider" 'test' @('--no-default-features', '--features', $provider)
    }
    Invoke-CargoCheck 'Offline native checkout example' 'run' @('--no-default-features', '--example', 'mock_checkout')
    Invoke-CargoCheck 'Zarinpal configuration example' 'run' @('--example', 'zarinpal_config')
    Invoke-CargoCheck 'Offline Laravel payment example' 'run' @('--features', 'laravel', '--example', 'laravel_payments')
    Invoke-CargoCheck 'Laravel base configuration' 'check' @('--no-default-features', '--features', 'laravel')
    Invoke-CargoCheck 'PostgreSQL base configuration' 'check' @('--no-default-features', '--features', 'postgres')
    foreach ($provider in @('payping', 'sepal', 'idpay', 'dorsa', 'soap')) {
        Invoke-CargoCheck "Laravel $provider configuration" 'check' @('--no-default-features', '--features', "laravel,$provider")
        Invoke-CargoCheck "PostgreSQL $provider configuration" 'check' @('--no-default-features', '--features', "postgres,$provider")
    }

    if (!$PostgresUrl) { $PostgresUrl = Start-TestPostgres }
    $env:IRAN_PAYMENT_TEST_BACKEND = 'postgres'
    $env:IRAN_PAYMENT_TEST_POSTGRES_URL = $PostgresUrl
    Invoke-CargoCheck 'PostgreSQL all-feature suite' 'test' @('--all-features')

    $env:RUSTDOCFLAGS = '-D warnings'
    Invoke-CargoCheck 'Rustdoc' 'doc' @('--all-features', '--no-deps')

    $auditArguments = @('-NoLogo', '-NoProfile', '-File', (Join-Path $PSScriptRoot 'audit.ps1'))
    if ($AuditExecutable) { $auditArguments += @('-AuditExecutable', $AuditExecutable) }
    if ($AdvisoryCacheOnly) { $auditArguments += '-AdvisoryCacheOnly' }
    Invoke-Check 'Dependency security validation' 'pwsh' $auditArguments
    Write-Host '[PASS] Local validation complete.'
} catch {
    Write-Error "[FAIL] $($_.Exception.Message)" -ErrorAction Continue
    exit 1
} finally {
    if ($container) {
        $label = & docker inspect --format '{{ index .Config.Labels "iran-payment-validation" }}' $container 2>$null
        if ($LASTEXITCODE -eq 0 -and $label -eq $containerLabel) {
            & docker stop $container | Out-Null
        }
    }
    $env:IRAN_PAYMENT_TEST_BACKEND = $previousBackend
    $env:IRAN_PAYMENT_TEST_POSTGRES_URL = $previousPostgresUrl
    $env:RUSTDOCFLAGS = $previousRustdocFlags
    Pop-Location
}
