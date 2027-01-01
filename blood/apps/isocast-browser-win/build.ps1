# Build, check, and test the Windows `isocast-browser.exe` helper binary.
# PowerShell 5.1 compatible, ASCII only.
[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'out'),
    [string]$Blood = 'blood',
    [string]$DbDir = '',
    [string]$NupkgPath = $env:ISOCAST_WEBVIEW2_NUPKG,
    [ValidateSet('', 'x64', 'arm64')]
    [string]$Arch = '',
    [switch]$Check,
    [switch]$Test
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$root = (Resolve-Path -LiteralPath $PSScriptRoot).Path
$fetchArgs = @{}
if ($NupkgPath) { $fetchArgs['NupkgPath'] = $NupkgPath }
if ($Arch) { $fetchArgs['Arch'] = $Arch }
$global:LASTEXITCODE = 0
& (Join-Path $root 'fetch-sdk.ps1') @fetchArgs
if ($LASTEXITCODE -and $LASTEXITCODE -ne 0) {
    throw "fetch-sdk.ps1 failed ($LASTEXITCODE)"
}

function Resolve-BloodExe([string]$Requested) {
    if ($Requested.IndexOfAny([char[]]@('\', '/')) -ge 0) {
        $full = [IO.Path]::GetFullPath($Requested)
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
            throw "Blood executable not found: $full"
        }
        return $full
    }
    $cmd = Get-Command $Requested -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $cmd) {
        throw "Blood executable not found on PATH: $Requested"
    }
    return $cmd.Source
}

function Resolve-ClangExe {
    if ($env:BLOOD_CC) {
        if (-not (Test-Path -LiteralPath $env:BLOOD_CC -PathType Leaf)) {
            throw "BLOOD_CC does not exist: $($env:BLOOD_CC)"
        }
        return [IO.Path]::GetFullPath($env:BLOOD_CC)
    }
    $cmd = Get-Command 'clang.exe' -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) {
        $lld = Join-Path (Split-Path -Parent $cmd.Source) 'lld-link.exe'
        if (Test-Path -LiteralPath $lld -PathType Leaf) {
            return $cmd.Source
        }
    }
    if ($env:ProgramFiles) {
        $llvm = Join-Path (Join-Path (Join-Path $env:ProgramFiles 'LLVM') 'bin') 'clang.exe'
        $lld = Join-Path (Split-Path -Parent $llvm) 'lld-link.exe'
        if ((Test-Path -LiteralPath $llvm -PathType Leaf) -and (Test-Path -LiteralPath $lld -PathType Leaf)) {
            return $llvm
        }
    }
    throw 'clang.exe (with sibling lld-link.exe) not found; set BLOOD_CC or install LLVM 16+'
}

$BloodExe = Resolve-BloodExe $Blood
$ClangExe = Resolve-ClangExe
$ClangBin = Split-Path -Parent $ClangExe
$null = New-Item -ItemType Directory -Path $OutDir -Force
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

$opt = if ($env:BLOOD_OPT) { $env:BLOOD_OPT } else { 'z' }
$lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'thin' }

$work = Join-Path ([IO.Path]::GetTempPath()) ('iso-browser-win-' + [guid]::NewGuid().ToString('N'))
$oldCpu = $env:BLOOD_CPU
$oldTc = $env:BLOOD_TOOLCHAIN
$oldCc = $env:BLOOD_CC
$oldPath = $env:PATH
$oldScrub = $env:BLOOD_RT_SCRUB
$oldNoCache = $env:BLOOD_RT_NOCACHE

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

try {
    $null = New-Item -ItemType Directory -Path (Join-Path $work 'native') -Force
    $null = New-Item -ItemType Directory -Path (Join-Path $work 'sdk') -Force
    Copy-Item -Path (Join-Path $root '*.blood') -Destination $work
    Copy-Item -Path (Join-Path $root 'native\*.cpp') -Destination (Join-Path $work 'native')
    Copy-Item -LiteralPath (Join-Path $root 'sdk\WebView2.h') -Destination (Join-Path $work 'sdk\WebView2.h')
    Copy-Item -LiteralPath (Join-Path $root 'sdk\WebView2LoaderStatic.lib') -Destination (Join-Path $work 'sdk\WebView2LoaderStatic.lib')

    $audioPath = Join-Path $root 'native\audio.js'
    $audioBytes = [IO.File]::ReadAllBytes($audioPath)
    if ($audioBytes.Length -eq 0) {
        throw "Empty audio script: $audioPath"
    }
    $sb = New-Object System.Text.StringBuilder ($audioBytes.Length * 4)
    for ($i = 0; $i -lt $audioBytes.Length; $i++) {
        $null = $sb.Append([int]$audioBytes[$i])
        $null = $sb.Append(',')
        if ((($i + 1) % 24) -eq 0) {
            $null = $sb.Append("`n")
        }
    }
    $null = $sb.Append("`n")
    [IO.File]::WriteAllText((Join-Path $work 'native\audio.inc'), $sb.ToString(), [Text.Encoding]::ASCII)

    if (-not $env:BLOOD_CPU) { $env:BLOOD_CPU = 'generic' }
    if (-not $env:BLOOD_TOOLCHAIN) { $env:BLOOD_TOOLCHAIN = 'local' }
    $env:BLOOD_CC = $ClangExe
    $env:PATH = "$ClangBin;$env:PATH"

    Push-Location -LiteralPath $work
    try {
        Invoke-Blood @('--all-errors', 'load', '.')
        if ($Check) {
            Invoke-Blood @('--all-errors', 'check', 'isocast-browser-win')
            Invoke-Blood @('lint', 'isocast-browser-win')
        }
        if ($Test) {
            $env:BLOOD_RT_SCRUB = '1'
            $env:BLOOD_RT_NOCACHE = '1'
            Invoke-Blood @('test', '--engine', 'native', 'isocast-browser-win')
        }
        $bin = Join-Path $OutDir 'isocast-browser.exe'
        Invoke-Blood @('build', '--release', '--opt', $opt, '--lto', $lto, 'isocast_browser_win.main', '-o', $bin)
        $strip = Get-Command 'llvm-strip.exe' -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($strip) {
            $prev = $ErrorActionPreference
            try {
                $ErrorActionPreference = 'Continue'
                $global:LASTEXITCODE = 0
                & $strip.Source $bin 2>&1 | ForEach-Object { Write-Host ([string]$_) }
                if ($LASTEXITCODE) { throw "llvm-strip failed ($LASTEXITCODE)" }
            } finally {
                $ErrorActionPreference = $prev
            }
        }
        Write-Host "$bin ($((Get-Item -LiteralPath $bin).Length) bytes)"
    } finally {
        Pop-Location
    }
} finally {
    $env:BLOOD_CPU = $oldCpu
    $env:BLOOD_TOOLCHAIN = $oldTc
    $env:BLOOD_CC = $oldCc
    $env:PATH = $oldPath
    $env:BLOOD_RT_SCRUB = $oldScrub
    $env:BLOOD_RT_NOCACHE = $oldNoCache
    if (Test-Path -LiteralPath $work) {
        Remove-Item -LiteralPath $work -Recurse -Force
    }
}
