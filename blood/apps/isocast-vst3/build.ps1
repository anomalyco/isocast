# Build, check, and test the Blood `isocast-vst3.exe` helper on Windows.
# PowerShell 5.1 compatible, ASCII only.
[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'out'),
    [string]$Blood = 'blood',
    [string]$DbDir = '',
    [switch]$Check,
    [switch]$Test
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$BloodExe = (Get-Command $Blood -CommandType Application | Select-Object -First 1).Source
$null = New-Item -ItemType Directory -Path $OutDir -Force
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

$opt = if ($env:BLOOD_OPT) { $env:BLOOD_OPT } else { 'z' }
$lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'full' }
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

Push-Location -LiteralPath $PSScriptRoot
try {
    if (-not $env:BLOOD_CPU) { $env:BLOOD_CPU = 'generic' }
    Invoke-Blood @('--all-errors', 'load', '.')
    if ($Check) {
        Invoke-Blood @('--all-errors', 'check', '.')
        Invoke-Blood @('lint', '--dead', '--entry', 'isocast_vst3.main')
    }
    if ($Test) {
        $env:BLOOD_RT_SCRUB = '1'
        $env:BLOOD_RT_NOCACHE = '1'
        Invoke-Blood @('test', '--engine', 'native', '.')
    }
    $bin = Join-Path $OutDir 'isocast-vst3.exe'
    Invoke-Blood @('build', '--release', '--opt', $opt, '--lto', $lto, 'isocast_vst3.main', '-o', $bin)
    $strip = Get-Command llvm-strip.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($strip) {
        $prev = $ErrorActionPreference
        try {
            $ErrorActionPreference = 'Continue'
            $global:LASTEXITCODE = 0
            & $strip.Source $bin 2>&1 | ForEach-Object { Write-Host ([string]$_) }
        } finally {
            $ErrorActionPreference = $prev
        }
    }
    Write-Host "isocast-vst3.exe: $((Get-Item -LiteralPath $bin).Length) bytes"
} finally {
    Pop-Location
    $env:BLOOD_CPU = $oldCpu
    $env:BLOOD_RT_SCRUB = $oldScrub
    $env:BLOOD_RT_NOCACHE = $oldCache
}
