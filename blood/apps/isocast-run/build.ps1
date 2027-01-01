# Build, lint, and test the sandboxed `isocast-run.exe` helper binary on Windows.
# PowerShell 5.1 compatible, ASCII only.
[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'out'),
    [string]$Blood = 'blood',
    [string]$BloodSrc = $env:BLOOD_SRC,
    [string]$PsychoScriptSrc = $env:PS_SRC,
    [string]$DbDir = '',
    [switch]$Check,
    [switch]$Test
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$root = $PSScriptRoot
$global:LASTEXITCODE = 0
& (Join-Path $root 'fetch-pkgs.ps1') -BloodSrc $BloodSrc -PsychoScriptSrc $PsychoScriptSrc
if ($LASTEXITCODE -and $LASTEXITCODE -ne 0) {
    throw "fetch-pkgs.ps1 failed ($LASTEXITCODE)"
}

$BloodExe = (Get-Command $Blood -CommandType Application | Select-Object -First 1).Source
$null = New-Item -ItemType Directory -Path $OutDir -Force
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

$opt = if ($env:BLOOD_OPT) { $env:BLOOD_OPT } else { 'z' }
$lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'thin' }
$oldCpu = $env:BLOOD_CPU
$oldScrub = $env:BLOOD_RT_SCRUB
$oldCache = $env:BLOOD_RT_NOCACHE

function Invoke-Blood {
    param([string[]]$Arguments)
    $allArgs = if ($DbDir) { @('--db', $DbDir) + $Arguments } else { $Arguments }
    $prev = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        $global:LASTEXITCODE = 0
        & $BloodExe @allArgs 2>&1 | ForEach-Object { Write-Host ([string]$_) }
        if ($LASTEXITCODE) { throw "Blood failed ($LASTEXITCODE): $($allArgs -join ' ')" }
    } finally {
        $ErrorActionPreference = $prev
    }
}

Push-Location -LiteralPath $root
try {
    if (-not $env:BLOOD_CPU) { $env:BLOOD_CPU = 'generic' }
    Invoke-Blood @('--all-errors', 'load', '.')
    if ($Check) {
        Invoke-Blood @('--all-errors', 'check', 'isocast_run')
        Invoke-Blood @('lint', '--dead', '--entry', 'isocast_run.main', 'isocast_run')
    }
    if ($Test) {
        $env:BLOOD_RT_SCRUB = '1'
        $env:BLOOD_RT_NOCACHE = '1'
        Invoke-Blood @('test', '--engine', 'native', 'isocast_run')
    }
    $bin = Join-Path $OutDir 'isocast-run.exe'
    Invoke-Blood @('build', '--release', '--opt', $opt, '--lto', $lto, 'isocast_run.main', '-o', $bin)
    Write-Host "$bin ($((Get-Item -LiteralPath $bin).Length) bytes)"
} finally {
    Pop-Location
    $env:BLOOD_CPU = $oldCpu
    $env:BLOOD_RT_SCRUB = $oldScrub
    $env:BLOOD_RT_NOCACHE = $oldCache
}
