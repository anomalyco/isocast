# Fetch and verify the pinned Microsoft.Web.WebView2 1.0.3800.47 SDK
# (matching Rust webview2-com-sys 0.39.1) into ./sdk.
# PowerShell 5.1 compatible, ASCII only.
[CmdletBinding()]
param(
    [string]$NupkgPath = $env:ISOCAST_WEBVIEW2_NUPKG,
    [ValidateSet('x64', 'arm64')]
    [string]$Arch = ''
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not $Arch) {
    $Arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
}

$version = '1.0.3800.47'
$nupkgUrl = "https://api.nuget.org/v3-flatcontainer/microsoft.web.webview2/$version/microsoft.web.webview2.$version.nupkg"
$nupkgSha = '56c9f26bdd07916a2d1949fb58a5c7e434dfa1173577dca879206050c4e718db'
$headerSha = '52174d99459f6c01927eb61671c22600e0aedbcdf59d38db36f52c32a6b55d61'
$licenseSha = '0af8f1b807512aae39c2ac1aa4d0cae65cabecb6fd554b8439a5162a0d6eca55'
$libSha = if ($Arch -eq 'arm64') {
    '4a1ca4b518337c508aa0d778b220c6e59558fce21f4fd0d79a6ea944dd9d5208'
} else {
    '89c6b872783b8f6c3cedbff618adb42082d455c615453ae10cfc753f1e8f25d8'
}

$root = (Resolve-Path -LiteralPath $PSScriptRoot).Path
$dest = Join-Path $root 'sdk'
$stamp = "${version}:${Arch}:${nupkgSha}:${headerSha}:${libSha}:${licenseSha}"

function Get-Sha256Hex([string]$path) {
    (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Test-StagedSdk([string]$dir) {
    $stampFile = Join-Path $dir '.stamp'
    $hFile = Join-Path $dir 'WebView2.h'
    $lFile = Join-Path $dir 'WebView2LoaderStatic.lib'
    $licFile = Join-Path $dir 'LICENSE.txt'
    if (-not (Test-Path -LiteralPath $stampFile -PathType Leaf)) { return $false }
    if (-not (Test-Path -LiteralPath $hFile -PathType Leaf)) { return $false }
    if (-not (Test-Path -LiteralPath $lFile -PathType Leaf)) { return $false }
    if (-not (Test-Path -LiteralPath $licFile -PathType Leaf)) { return $false }
    if (([IO.File]::ReadAllText($stampFile).Trim()) -cne $stamp) { return $false }
    if ((Get-Sha256Hex $hFile) -cne $headerSha) { return $false }
    if ((Get-Sha256Hex $lFile) -cne $libSha) { return $false }
    if ((Get-Sha256Hex $licFile) -cne $licenseSha) { return $false }
    return $true
}

if (Test-StagedSdk $dest) {
    Write-Host "sdk/ verified (Microsoft.Web.WebView2 $version, $Arch)"
    exit 0
}

function Get-UrlWithRetry([string]$url, [string]$outFile) {
    $attempt = 0
    while ($true) {
        $attempt++
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $outFile -TimeoutSec 60
            return
        } catch {
            if ($attempt -ge 3) { throw }
            Start-Sleep -Seconds $attempt
        }
    }
}

$tmp = Join-Path $root ('.sdk-stage.' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $tmp -Force
$prevProg = $ProgressPreference
try {
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $pkgFile = Join-Path $tmp 'webview2.nupkg'
    if ($NupkgPath) {
        if (-not (Test-Path -LiteralPath $NupkgPath -PathType Leaf)) {
            throw "WebView2 nupkg not found: $NupkgPath"
        }
        Copy-Item -LiteralPath $NupkgPath -Destination $pkgFile -Force
    } else {
        Get-UrlWithRetry -url $nupkgUrl -outFile $pkgFile
    }
    $actualPkg = Get-Sha256Hex $pkgFile
    if ($actualPkg -cne $nupkgSha) {
        throw "WebView2 nupkg SHA-256 mismatch: expected $nupkgSha, got $actualPkg"
    }

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($pkgFile)
    try {
        $items = @(
            @('build/native/include/WebView2.h', 'WebView2.h', $headerSha),
            @("build/native/$Arch/WebView2LoaderStatic.lib", 'WebView2LoaderStatic.lib', $libSha),
            @('LICENSE.txt', 'LICENSE.txt', $licenseSha)
        )
        foreach ($item in $items) {
            $entry = $zip.GetEntry($item[0])
            if (-not $entry) {
                throw "Missing entry in WebView2 nupkg: $($item[0])"
            }
            $outPath = Join-Path $tmp $item[1]
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $outPath, $true)
            $got = Get-Sha256Hex $outPath
            if ($got -cne $item[2]) {
                throw "SHA-256 mismatch for $($item[0]): expected $($item[2]), got $got"
            }
        }
    } finally {
        $zip.Dispose()
    }
    Remove-Item -LiteralPath $pkgFile -Force
    [IO.File]::WriteAllText((Join-Path $tmp '.stamp'), $stamp + "`n", [Text.Encoding]::ASCII)
    if (Test-Path -LiteralPath $dest) {
        Remove-Item -LiteralPath $dest -Recurse -Force
    }
    Move-Item -LiteralPath $tmp -Destination $dest
    Write-Host "staged and verified sdk/ (Microsoft.Web.WebView2 $version, $Arch)"
} finally {
    $ProgressPreference = $prevProg
    if (Test-Path -LiteralPath $tmp) {
        Remove-Item -LiteralPath $tmp -Recurse -Force
    }
}
