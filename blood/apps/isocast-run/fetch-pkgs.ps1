# Stage pinned PsychoScript core and Blood v0.0.28 pkg/regex into ./pkg,
# verify every unmodified file against pkg.sha256, apply
# patches/psychoscript.patch with zero fuzz, and verify the post-patch
# manifest on every build. PowerShell 5.1 compatible, ASCII only.
[CmdletBinding()]
param(
    [string]$BloodSrc = $env:BLOOD_SRC,
    [string]$PsychoScriptSrc = $env:PS_SRC
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$root = (Resolve-Path -LiteralPath $PSScriptRoot).Path
$bloodRev = 'c3b7430d145ebedb7248e0b92a86780d14c8c211'
$psRev = 'aebf7d674d4c1467d543d125d1b00e3827797ac8'
$dest = Join-Path $root 'pkg'
$sumsPath = Join-Path $root 'pkg.sha256'
$patchPath = Join-Path $root 'patches\psychoscript.patch'

function Get-Sha256Hex([string]$path) {
    (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Test-Manifest([string]$dir, [string]$manifestPath, [int]$expectedCount) {
    if (-not (Test-Path -LiteralPath $manifestPath)) { return $false }
    $entries = @([IO.File]::ReadAllLines($manifestPath) | Where-Object { $_.Trim() })
    if ($entries.Count -ne $expectedCount) { return $false }
    $actual = @(Get-ChildItem -LiteralPath (Join-Path $dir 'psychoscript'), (Join-Path $dir 'regex') -File -Recurse -ErrorAction SilentlyContinue)
    if ($actual.Count -ne $expectedCount) { return $false }
    foreach ($line in $entries) {
        $parts = $line.Trim() -split '\s+', 2
        if ($parts.Length -ne 2) { return $false }
        $target = Join-Path $dir ($parts[1].Trim().Replace('/', '\'))
        if (-not (Test-Path -LiteralPath $target)) { return $false }
        if ((Get-Sha256Hex $target) -cne $parts[0].ToLowerInvariant()) { return $false }
    }
    return $true
}

function Get-UrlWithRetry([string]$url, [string]$outFile) {
    $attempt = 0
    while ($true) {
        $attempt++
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $outFile -TimeoutSec 30
            return
        } catch {
            if ($attempt -ge 3) { throw }
            Start-Sleep -Seconds $attempt
        }
    }
}

$expectedCount = @([IO.File]::ReadAllLines($sumsPath) | Where-Object { $_.Trim() }).Count
$stamp = (Get-Sha256Hex $sumsPath) + ':' + (Get-Sha256Hex $patchPath)
$stampFile = Join-Path $dest '.stamp'
$postManifest = Join-Path $dest '.post-patch.sha256'

if ((Test-Path -LiteralPath (Join-Path $dest 'psychoscript\src')) -and
    (Test-Path -LiteralPath (Join-Path $dest 'regex')) -and
    (Test-Path -LiteralPath $stampFile)) {
    if (([IO.File]::ReadAllText($stampFile).Trim()) -ceq $stamp) {
        if (Test-Manifest $dest $postManifest $expectedCount) {
            Write-Host "pkg/ verified against post-patch manifest ($expectedCount files, ps=$psRev blood=$bloodRev)"
            exit 0
        }
    }
}

$tmp = Join-Path $root ('.pkg-stage.' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $tmp -Force
$prevProg = $ProgressPreference
try {
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $lines = [IO.File]::ReadAllLines($sumsPath)
    $relFiles = New-Object System.Collections.Generic.List[string]
    foreach ($line in $lines) {
        $trimmed = $line.Trim()
        if (-not $trimmed) { continue }
        $parts = $trimmed -split '\s+', 2
        if ($parts.Length -ne 2) { throw "Malformed pkg.sha256 line: $line" }
        $expected = $parts[0].ToLowerInvariant()
        $relPath = $parts[1].Trim()
        $relFiles.Add($relPath)
        $target = Join-Path $tmp ($relPath.Replace('/', '\'))
        $parent = Split-Path -Parent $target
        if (-not (Test-Path -LiteralPath $parent)) {
            $null = New-Item -ItemType Directory -Path $parent -Force
        }
        if ($relPath.StartsWith('psychoscript/')) {
            $sub = $relPath.Substring(13)
            if ($PsychoScriptSrc) {
                $src = if ($sub -ceq 'LICENSE') {
                    Join-Path $PsychoScriptSrc 'LICENSE'
                } else {
                    Join-Path $PsychoScriptSrc ('blood\psychoscript\' + $sub.Replace('/', '\'))
                }
                Copy-Item -LiteralPath $src -Destination $target -Force
            } else {
                $url = if ($sub -ceq 'LICENSE') {
                    "https://raw.githubusercontent.com/anomalyco/psychoscript/$psRev/LICENSE"
                } else {
                    "https://raw.githubusercontent.com/anomalyco/psychoscript/$psRev/blood/psychoscript/$sub"
                }
                Get-UrlWithRetry -url $url -outFile $target
            }
        } elseif ($relPath.StartsWith('regex/')) {
            $sub = $relPath.Substring(6)
            if ($BloodSrc) {
                $src = if ($sub -ceq 'LICENSE') {
                    Join-Path $BloodSrc 'LICENSE'
                } else {
                    Join-Path $BloodSrc ('pkg\regex\' + $sub.Replace('/', '\'))
                }
                Copy-Item -LiteralPath $src -Destination $target -Force
            } else {
                $url = if ($sub -ceq 'LICENSE') {
                    "https://raw.githubusercontent.com/anomalyco/blood/$bloodRev/LICENSE"
                } else {
                    "https://raw.githubusercontent.com/anomalyco/blood/$bloodRev/pkg/regex/$sub"
                }
                Get-UrlWithRetry -url $url -outFile $target
            }
        } else {
            throw "Unexpected entry in pkg.sha256: $relPath"
        }
        $actual = Get-Sha256Hex $target
        if ($actual -cne $expected) {
            throw "SHA-256 mismatch for ${relPath}: expected $expected, got $actual"
        }
    }

    $git = Get-Command git -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $git) {
        throw 'git is required to apply patches/psychoscript.patch'
    }
    $oldCeil = $env:GIT_CEILING_DIRECTORIES
    Push-Location -LiteralPath $tmp
    try {
        $env:GIT_CEILING_DIRECTORIES = $root
        $global:LASTEXITCODE = 0
        & $git.Source apply --whitespace=nowarn $patchPath
        if ($LASTEXITCODE -ne 0) {
            throw "git apply failed with exit code $LASTEXITCODE"
        }
    } finally {
        $env:GIT_CEILING_DIRECTORIES = $oldCeil
        Pop-Location
    }
    if (-not ([IO.File]::ReadAllText((Join-Path $tmp 'psychoscript\src\runtime.blood')).Contains('rt_set_disable_modules'))) {
        throw 'psychoscript.patch did not apply cleanly'
    }
    if (-not ([IO.File]::ReadAllText((Join-Path $tmp 'psychoscript\src\builtin\core.blood')).Contains('bi_core_charge_bulk'))) {
        throw 'psychoscript.patch B1 charging hunk did not apply cleanly'
    }

    $postLines = New-Object System.Collections.Generic.List[string]
    foreach ($rf in ($relFiles | Sort-Object)) {
        $h = Get-Sha256Hex (Join-Path $tmp ($rf.Replace('/', '\')))
        $postLines.Add("$h  $rf")
    }
    [IO.File]::WriteAllText((Join-Path $tmp '.post-patch.sha256'), ($postLines -join "`n") + "`n", [Text.Encoding]::ASCII)
    [IO.File]::WriteAllText((Join-Path $tmp '.stamp'), $stamp + "`n", [Text.Encoding]::ASCII)
    if (Test-Path -LiteralPath $dest) {
        Remove-Item -LiteralPath $dest -Recurse -Force
    }
    Move-Item -LiteralPath $tmp -Destination $dest
    Write-Host "staged, verified, and patched pkg/{psychoscript,regex} ($expectedCount files, ps=$psRev blood=$bloodRev)"
} finally {
    $ProgressPreference = $prevProg
    if (Test-Path -LiteralPath $tmp) {
        Remove-Item -LiteralPath $tmp -Recurse -Force
    }
}
