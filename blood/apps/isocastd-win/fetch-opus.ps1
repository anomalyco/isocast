# Fetch, verify, and statically build pinned libopus 1.5.2 for Windows isocastd.
# PowerShell 5.1 compatible, ASCII only, LF line endings.
[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'opus'),
    [string]$CacheDir = '',
    [string]$TarballPath = $env:ISOCAST_OPUS_TARBALL,
    [ValidateSet('', 'x64', 'arm64')]
    [string]$Arch = ''
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$OpusVersion = '1.5.2'
$TarballUrl = 'https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz'
$TarballSha256 = '65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1'

if (-not $Arch) {
    $procArch = if ($env:PROCESSOR_ARCHITECTURE) { $env:PROCESSOR_ARCHITECTURE.ToUpperInvariant() } else { 'AMD64' }
    if ($procArch -eq 'ARM64') { $Arch = 'arm64' } else { $Arch = 'x64' }
}
$CmakeArch = if ($Arch -eq 'arm64') { 'ARM64' } else { 'x64' }
$StampKey = "opus-$OpusVersion-$TarballSha256-$Arch-md-v1"

function Test-StagedOpus([string]$Dir) {
    $lib = Join-Path $Dir 'lib\opus.lib'
    $hdr = Join-Path $Dir 'include\opus\opus.h'
    $stamp = Join-Path $Dir '.stamp'
    if (-not (Test-Path -LiteralPath $lib -PathType Leaf)) { return $false }
    if (-not (Test-Path -LiteralPath $hdr -PathType Leaf)) { return $false }
    if (-not (Test-Path -LiteralPath $stamp -PathType Leaf)) { return $false }
    return ([IO.File]::ReadAllText($stamp).Trim() -ceq $StampKey)
}

function Get-FileSha256([string]$Path) {
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Invoke-Checked {
    param(
        [Parameter(Mandatory = $true)][string]$Exe,
        [string[]]$Arguments = @(),
        [string]$Label = ''
    )
    $prev = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = 0
    $out = @()
    try {
        $out = @(& $Exe @Arguments 2>&1)
        $rc = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prev
    }
    foreach ($line in $out) {
        Write-Host ([string]$line)
    }
    if ($rc -ne 0) {
        $what = if ($Label) { $Label } else { "$Exe $($Arguments -join ' ')" }
        throw "command failed (code $rc): $what"
    }
}

function Resolve-CmakeExe {
    $cmd = Get-Command 'cmake.exe' -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) { return $cmd.Source }
    if ($env:ProgramFiles) {
        $cand = Join-Path (Join-Path (Join-Path $env:ProgramFiles 'CMake') 'bin') 'cmake.exe'
        if (Test-Path -LiteralPath $cand -PathType Leaf) { return $cand }
    }
    throw 'cmake.exe not found; install CMake 3.16+ to build libopus'
}

function Copy-StagedOpus([string]$SrcDir, [string]$DstDir) {
    $null = New-Item -ItemType Directory -Path (Join-Path $DstDir 'include\opus') -Force
    $null = New-Item -ItemType Directory -Path (Join-Path $DstDir 'lib') -Force
    Copy-Item -Path (Join-Path $SrcDir 'include\opus\*.h') -Destination (Join-Path $DstDir 'include\opus') -Force
    Copy-Item -LiteralPath (Join-Path $SrcDir 'lib\opus.lib') -Destination (Join-Path $DstDir 'lib\opus.lib') -Force
    [IO.File]::WriteAllText((Join-Path $DstDir '.stamp'), "$StampKey`n", [Text.Encoding]::ASCII)
}

if (Test-StagedOpus $OutDir) {
    Write-Host "libopus $OpusVersion ($Arch) already staged at $OutDir"
    exit 0
}

$CacheStage = ''
if ($CacheDir) {
    $CacheStage = Join-Path $CacheDir "opus-$OpusVersion-$Arch"
    if (Test-StagedOpus $CacheStage) {
        Copy-StagedOpus $CacheStage $OutDir
        Write-Host "libopus $OpusVersion ($Arch) restored from cache $CacheStage"
        exit 0
    }
}

$work = Join-Path ([IO.Path]::GetTempPath()) ('iso-opus-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $work -Force
try {
    $archive = ''
    if ($TarballPath) {
        if (-not (Test-Path -LiteralPath $TarballPath -PathType Leaf)) {
            throw "libopus tarball not found: $TarballPath"
        }
        $archive = (Resolve-Path -LiteralPath $TarballPath).Path
    } elseif ($CacheDir) {
        $null = New-Item -ItemType Directory -Path $CacheDir -Force
        $cachedArchive = Join-Path $CacheDir "opus-$OpusVersion.tar.gz"
        if ((Test-Path -LiteralPath $cachedArchive -PathType Leaf) -and ((Get-FileSha256 $cachedArchive) -ceq $TarballSha256)) {
            $archive = $cachedArchive
        } else {
            $tmpDl = Join-Path $work "opus-$OpusVersion.tar.gz"
            Write-Host "Downloading libopus $OpusVersion from $TarballUrl"
            Invoke-Checked -Exe 'curl.exe' -Arguments @('-fLsS', '--connect-timeout', '20', '--max-time', '120', '--retry', '3', '-o', $tmpDl, $TarballUrl) -Label 'download libopus'
            $actual = Get-FileSha256 $tmpDl
            if ($actual -cne $TarballSha256) {
                throw "libopus tarball SHA-256 mismatch: expected $TarballSha256, got $actual"
            }
            Copy-Item -LiteralPath $tmpDl -Destination $cachedArchive -Force
            $archive = $cachedArchive
        }
    } else {
        $archive = Join-Path $work "opus-$OpusVersion.tar.gz"
        Write-Host "Downloading libopus $OpusVersion from $TarballUrl"
        Invoke-Checked -Exe 'curl.exe' -Arguments @('-fLsS', '--connect-timeout', '20', '--max-time', '120', '--retry', '3', '-o', $archive, $TarballUrl) -Label 'download libopus'
    }

    $hash = Get-FileSha256 $archive
    if ($hash -cne $TarballSha256) {
        throw "libopus tarball SHA-256 mismatch: expected $TarballSha256, got $hash"
    }

    $srcRoot = Join-Path $work 'src'
    $null = New-Item -ItemType Directory -Path $srcRoot -Force
    Invoke-Checked -Exe 'tar.exe' -Arguments @('-xzf', $archive, '-C', $srcRoot) -Label 'extract libopus'
    $opusSrc = Join-Path $srcRoot "opus-$OpusVersion"
    if (-not (Test-Path -LiteralPath (Join-Path $opusSrc 'CMakeLists.txt') -PathType Leaf)) {
        throw "Unexpected libopus archive layout: missing $opusSrc\CMakeLists.txt"
    }

    $refLicense = Join-Path $PSScriptRoot 'LICENSE-libopus'
    $pkgLicense = Join-Path $opusSrc 'COPYING'
    if (-not (Test-Path -LiteralPath $refLicense -PathType Leaf) -or -not (Test-Path -LiteralPath $pkgLicense -PathType Leaf)) {
        throw 'Missing LICENSE-libopus or extracted opus COPYING'
    }
    $refText = ([IO.File]::ReadAllText($refLicense) -replace "`r`n", "`n").Trim()
    $pkgText = ([IO.File]::ReadAllText($pkgLicense) -replace "`r`n", "`n").Trim()
    if ($refText -cne $pkgText) {
        throw 'Extracted libopus COPYING does not match LICENSE-libopus'
    }

    $cmakeExe = Resolve-CmakeExe
    $buildDir = Join-Path $work 'build'
    Invoke-Checked -Exe $cmakeExe -Arguments @(
        '-S', $opusSrc,
        '-B', $buildDir,
        '-A', $CmakeArch,
        '-DBUILD_SHARED_LIBS=OFF',
        '-DOPUS_BUILD_SHARED_LIBRARY=OFF',
        '-DOPUS_BUILD_STATIC_LIBRARY=ON',
        '-DOPUS_BUILD_TESTING=OFF',
        '-DOPUS_BUILD_PROGRAMS=OFF',
        '-DOPUS_ENABLE_FLOAT_API=ON',
        '-DOPUS_STATIC_RUNTIME=OFF',
        '-DOPUS_INSTALL_PKG_CONFIG_MODULE=OFF',
        '-DOPUS_INSTALL_CMAKE_CONFIG_MODULE=OFF',
        "-DOPUS_PACKAGE_VERSION=$OpusVersion"
    ) -Label 'cmake configure libopus'

    $jobs = if ($env:BLOOD_JOBS -and ($env:BLOOD_JOBS -match '^\d+$')) { $env:BLOOD_JOBS } else { '4' }
    Invoke-Checked -Exe $cmakeExe -Arguments @(
        '--build', $buildDir,
        '--config', 'Release',
        '--target', 'opus',
        '--parallel', $jobs
    ) -Label 'cmake build libopus'

    $builtLib = Join-Path $buildDir 'Release\opus.lib'
    if (-not (Test-Path -LiteralPath $builtLib -PathType Leaf)) {
        $builtLib = Join-Path $buildDir 'opus.lib'
    }
    if (-not (Test-Path -LiteralPath $builtLib -PathType Leaf)) {
        throw "Static libopus build did not produce opus.lib under $buildDir"
    }

    $stageTmp = Join-Path $work 'stage'
    $null = New-Item -ItemType Directory -Path (Join-Path $stageTmp 'include\opus') -Force
    $null = New-Item -ItemType Directory -Path (Join-Path $stageTmp 'lib') -Force
    Copy-Item -Path (Join-Path $opusSrc 'include\*.h') -Destination (Join-Path $stageTmp 'include\opus') -Force
    Copy-Item -LiteralPath $builtLib -Destination (Join-Path $stageTmp 'lib\opus.lib') -Force
    [IO.File]::WriteAllText((Join-Path $stageTmp '.stamp'), "$StampKey`n", [Text.Encoding]::ASCII)

    Copy-StagedOpus $stageTmp $OutDir
    if ($CacheStage) {
        Copy-StagedOpus $stageTmp $CacheStage
    }
    $libBytes = (Get-Item -LiteralPath (Join-Path $OutDir 'lib\opus.lib')).Length
    Write-Host "Built static libopus $OpusVersion ($Arch): $libBytes bytes"
} finally {
    if (Test-Path -LiteralPath $work) {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}
