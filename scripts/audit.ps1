# Verify current RustSec advisories and every exact locked crates.io version.
# Network operations have bounded deadlines; the official Git index is a fallback.
[CmdletBinding()]
param(
    [string]$AuditExecutable,
    [switch]$AdvisoryCacheOnly
)

$ErrorActionPreference = 'Stop'
$repository = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path

function Invoke-Bounded {
    param([string]$Program, [string[]]$Arguments, [int]$TimeoutSeconds = 90)
    $info = [System.Diagnostics.ProcessStartInfo]::new()
    $info.FileName = (Get-Command $Program -CommandType Application | Select-Object -First 1).Source
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.WorkingDirectory = $repository
    foreach ($argument in $Arguments) { $info.ArgumentList.Add($argument) }
    $process = [System.Diagnostics.Process]::Start($info)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit($TimeoutSeconds * 1000)) {
            $process.Kill($true)
            $process.WaitForExit()
            throw "$Program exceeded its $($TimeoutSeconds)s deadline"
        }
        if ($stderr.GetAwaiter().GetResult()) { Write-Host $stderr.GetAwaiter().GetResult() }
        if ($process.ExitCode -ne 0) {
            Write-Host $stdout.GetAwaiter().GetResult()
            throw "$Program exited with code $($process.ExitCode)"
        }
        return $stdout.GetAwaiter().GetResult().Trim()
    } finally {
        $process.Dispose()
    }
}

function Get-OfficialRevision {
    param([string]$Repository, [string]$Branch)
    $timeout = @{ TimeoutSec = 15 }
    if ((Get-Command Invoke-RestMethod).Parameters.ContainsKey('OperationTimeoutSeconds')) {
        $timeout.OperationTimeoutSeconds = 15
    }
    for ($attempt = 0; $attempt -lt 2; $attempt++) {
        try {
            $reply = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repository/git/ref/heads/$Branch" -NoProxy:($attempt -eq 0) @timeout
            if ($reply.object.type -ne 'commit' -or $reply.object.sha -cnotmatch '^[a-f0-9]{40}$') {
                throw 'Invalid official reference response'
            }
            return $reply.object.sha
        } catch {
            if ($attempt -eq 1) { throw "Could not verify the official $Repository revision" }
        }
    }
}

function Get-VerifiedAdvisoryDatabase {
    $revision = Get-OfficialRevision 'RustSec/advisory-db' 'main'
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    $cache = Join-Path $cargoHome 'advisory-db'
    $database = Join-Path ([System.IO.Path]::GetTempPath()) "iran-payment-audit-$([Guid]::NewGuid().ToString('N'))"
    Invoke-Bounded 'git' @('init', '--quiet', $database) 15 | Out-Null
    $fetch = @('-C', $database, '-c', 'http.lowSpeedLimit=1000', '-c', 'http.lowSpeedTime=15',
        'fetch', '--depth=1', '--no-tags')
    $fetched = $false
    if (Test-Path -LiteralPath $cache) {
        try {
            $cachedRevision = Invoke-Bounded 'git' @('-C', $cache, 'rev-parse', 'HEAD') 15
            if ($cachedRevision -ceq $revision) {
                # Fetch the pinned commit without importing the cache's working tree.
                Invoke-Bounded 'git' ($fetch + @($cache, $revision)) 60 | Out-Null
                $fetched = $true
            }
        } catch {
            Write-Warning 'The local advisory cache could not supply the verified revision. Fetching it from RustSec.'
        }
    }
    if (!$fetched) {
        # Fetch the exact revision even if the primary branch advances after
        # the reference lookup. Checkout below still validates the snapshot.
        Invoke-Bounded 'git' ($fetch + @('https://github.com/RustSec/advisory-db.git', $revision)) 90 | Out-Null
    }
    Invoke-Bounded 'git' @('-C', $database, 'checkout', '--detach', $revision) 60 | Out-Null
    $actual = Invoke-Bounded 'git' @('-C', $database, 'rev-parse', 'HEAD') 15
    $dirty = Invoke-Bounded 'git' @('-C', $database, 'status', '--porcelain') 15
    if ($actual -cne $revision -or $dirty) { throw 'Advisory database revision or integrity check failed' }
    Write-Host "[PASS] Current RustSec advisory revision $revision"
    return $database
}

function Test-LockedRegistry {
    $lockText = Get-Content -Raw -LiteralPath 'Cargo.lock'
    $packages = foreach ($block in $lockText -split '(?m)^\[\[package\]\]\r?$') {
        $source = [regex]::Match($block, '(?m)^source = "([^"]+)"')
        if (!$source.Success -or !$source.Groups[1].Value.StartsWith('registry+')) { continue }
        if ($source.Groups[1].Value -ne 'registry+https://github.com/rust-lang/crates.io-index') {
            throw 'The fallback supports only the official crates.io registry'
        }
        $name = [regex]::Match($block, '(?m)^name = "([a-zA-Z0-9_-]+)"')
        $version = [regex]::Match($block, '(?m)^version = "([^"]+)"')
        $checksum = [regex]::Match($block, '(?m)^checksum = "([a-f0-9]{64})"')
        if (!$name.Success -or !$version.Success -or !$checksum.Success) { throw 'Malformed Cargo.lock registry package entry' }
        [pscustomobject]@{ Name = $name.Groups[1].Value; Version = $version.Groups[1].Value; Checksum = $checksum.Groups[1].Value }
    }
    $groups = @($packages | Group-Object -Property Name)
    if ($groups.Count -eq 0) { throw 'No locked registry package entries were found' }

    $indexRevision = $null
    try {
        $indexRevision = Get-OfficialRevision 'rust-lang/crates.io-index' 'master'
        Write-Host "[INFO] Official Git index fallback revision $indexRevision"
    } catch {
        Write-Warning 'The official Git index revision could not be verified. The sparse index must cover every locked version.'
    }

    $results = @($groups | ForEach-Object -Parallel {
        $group = $_
        $name = $group.Name.ToLowerInvariant()
        $timeout = @{ TimeoutSec = 12 }
        if ((Get-Command Invoke-WebRequest).Parameters.ContainsKey('OperationTimeoutSeconds')) {
            $timeout.OperationTimeoutSeconds = 12
        }
        $path = switch ($name.Length) {
            1 { "1/$name" }
            2 { "2/$name" }
            3 { "3/$($name.Substring(0,1))/$name" }
            default { "$($name.Substring(0,2))/$($name.Substring(2,2))/$name" }
        }
        $revision = $using:indexRevision
        $sources = @("https://index.crates.io/$path")
        if ($revision) { $sources += "https://raw.githubusercontent.com/rust-lang/crates.io-index/$revision/$path" }
        $verified = $false
        foreach ($uri in $sources) {
            for ($attempt = 0; $attempt -lt 2; $attempt++) {
                try {
                    $reply = Invoke-WebRequest -Uri $uri -NoProxy:($attempt -eq 0) @timeout -ErrorAction Stop
                    $entries = @{}
                    foreach ($line in $reply.Content -split '\r?\n') {
                        if (!$line) { continue }
                        $entry = ConvertFrom-Json -InputObject $line -ErrorAction Stop
                        if ($group.Group.Version -ccontains $entry.vers) {
                            if ($entry.yanked -isnot [bool] -or $entry.name -ine $name -or $entries.ContainsKey($entry.vers)) {
                                throw 'Malformed or duplicate registry entry'
                            }
                            $entries[$entry.vers] = $entry
                        }
                    }
                    $issues = @(
                        foreach ($package in $group.Group) {
                            $entry = $entries[$package.Version]
                            if (!$entry -or $entry.yanked -or $entry.cksum -cne $package.Checksum) {
                                "$name $($package.Version) is absent, yanked or has a checksum mismatch"
                            }
                        }
                    )
                    [pscustomobject]@{
                        Name = $name
                        Source = if ($uri.StartsWith('https://index.crates.io/')) { 'sparse' } else { 'git' }
                        Issues = $issues
                    }
                    $verified = $true
                    break
                } catch {
                    # The fallback covers transport or malformed index responses.
                    # A valid negative registry result is emitted above and fails validation.
                    if ($_.Exception.Response -and [int]$_.Exception.Response.StatusCode -eq 404) {
                        [pscustomobject]@{ Name = $name; Source = 'missing'; Issues = @("$name is absent from the official registry index") }
                        $verified = $true
                        break
                    }
                }
            }
            if ($verified) { break }
        }
        if (!$verified) {
            [pscustomobject]@{ Name = $name; Source = 'unverified'; Issues = @("$name registry lookup could not be verified") }
        }
    } -ThrottleLimit 12)
    $issues = @($results | ForEach-Object { $_.Issues })
    if ($results.Count -ne $groups.Count -or $issues.Count -ne 0) {
        $issues | ForEach-Object { Write-Warning $_ }
        throw "Registry verification failed for $($issues.Count) entries"
    }
    $sparse = @($results | Where-Object Source -eq 'sparse').Count
    $git = @($results | Where-Object Source -eq 'git').Count
    Write-Host "[PASS] Live registry verification ($($packages.Count) locked versions, $sparse sparse packages, $git pinned Git index packages)"
}

Push-Location -LiteralPath $repository
try {
    if (!$AuditExecutable) { $AuditExecutable = 'cargo' }
    $arguments = @('audit', '--no-fetch', '--no-yanked')
    if ($AdvisoryCacheOnly) {
        Write-Warning 'Cargo Audit will use cached advisories and skip live registry yank checks.'
    } else {
        $database = Get-VerifiedAdvisoryDatabase
        $arguments += @('--db', $database)
    }
    $auditOutput = Invoke-Bounded $AuditExecutable $arguments 120
    if ($auditOutput) { Write-Host $auditOutput }
    if (!$AdvisoryCacheOnly) { Test-LockedRegistry }
    Write-Host '[PASS] Dependency security validation'
} catch {
    Write-Error "[FAIL] $($_.Exception.Message)" -ErrorAction Continue
    exit 1
} finally {
    Pop-Location
}
