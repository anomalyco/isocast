[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'out'),
    [string]$Blood = 'blood',
    [string]$CacheDir = '',
    [string]$OpusTarball = $env:ISOCAST_OPUS_TARBALL,
    [switch]$Check,
    [switch]$Test
)

$ErrorActionPreference = 'Stop'
function Invoke-Native {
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

# Keep the checkout intact when the workspace also contains other platforms.
# Links the pinned anomaly_awslc archives from pkg/*/awslc (runtime CPUID dispatch).
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$Blood = (Get-Command $Blood -CommandType Application | Select-Object -First 1).Source
$null = New-Item -ItemType Directory -Force -Path $OutDir
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path
$work = Join-Path ([IO.Path]::GetTempPath()) ('iso-build-' + [guid]::NewGuid().ToString('N'))
$oldCpu = $env:BLOOD_CPU
$oldToolchain = $env:BLOOD_TOOLCHAIN
$env:BLOOD_CPU = 'generic'
$env:BLOOD_TOOLCHAIN = 'local'
try {
    $app = Join-Path $work 'apps\isocastd-win'
    $null = New-Item -ItemType Directory -Path "$app\native" -Force
    Copy-Item -LiteralPath "$root\pkg" -Destination "$work\pkg" -Recurse
    foreach ($nested in @('pkg\workspace.blood', 'pkg\package.lock')) {
        $nestedPath = Join-Path $work $nested
        if (Test-Path -LiteralPath $nestedPath) { Remove-Item -LiteralPath $nestedPath -Force }
    }
    foreach ($rel in @(
        'mediaio\posix', 'ipc\unix', 'reactor\posix',
        'frame\iosurface', 'compositor\metal', 'audiograph\coreaudio',
        'codec\vt', 'codec\audiotoolbox', 'capture\sck', 'capture\avf',
        'display\calayer', 'typeset\coretext', 'secrets\keychain',
        'frame\dmabuf', 'codec\nvenc\package.blood', 'codec\nvenc\live.blood', 'codec\nvenc\native', 'codec\vaapi',
        'compositor\vulkan', 'audiograph\pipewire', 'capture\v4l2',
        'capture\pipewire', 'display\wayland', 'secrets\secretservice', 'typeset\pango'
    )) {
        $drop = Join-Path $work "pkg\$rel"
        if (Test-Path -LiteralPath $drop) { Remove-Item -LiteralPath $drop -Recurse -Force }
    }
    Copy-Item -LiteralPath "$root\apps\isocastd-core" -Destination "$work\apps\isocastd-core" -Recurse
    $version = & "$root\product-version.ps1"
    [IO.File]::WriteAllText("$work\apps\isocastd-core\build.blood", "namespace isocastd_core`npriv const PRODUCT: str = `"$version`"`n", [Text.Encoding]::ASCII)
    $opusStage = Join-Path $PSScriptRoot 'opus'
    $fetchOpusArgs = @{ OutDir = $opusStage }
    if ($CacheDir) { $fetchOpusArgs['CacheDir'] = $CacheDir }
    if ($OpusTarball) { $fetchOpusArgs['TarballPath'] = $OpusTarball }
    & (Join-Path $PSScriptRoot 'fetch-opus.ps1') @fetchOpusArgs
    if ($LASTEXITCODE -and $LASTEXITCODE -ne 0) {
        throw "fetch-opus.ps1 failed ($LASTEXITCODE)"
    }
    Copy-Item -Path "$PSScriptRoot\*.blood" -Destination $app
    Copy-Item -Path "$PSScriptRoot\native\*.c" -Destination "$app\native"
    Copy-Item -LiteralPath $opusStage -Destination "$app\opus" -Recurse
    if (Test-Path -LiteralPath "$PSScriptRoot\package.lock") {
        Copy-Item -LiteralPath "$PSScriptRoot\package.lock" -Destination $work
    }
    [IO.File]::WriteAllText("$work\workspace.blood", 'Workspace { toolchain: "0.0.28", members: ["pkg/**", "apps/*"] }' + "`n")

    & "$work\pkg\compositor\d3d11\build-shaders.ps1" -OutDir "$work\cso"
    $header = New-Object Text.StringBuilder
    $rows = @()
    foreach ($name in 'vs_layer', 'vs_full', 'ps_layer', 'ps_scale', 'ps_y', 'ps_uv', 'ps_rgb') {
        $bytes = [IO.File]::ReadAllBytes("$work\cso\$name.cso")
        if ([Text.Encoding]::ASCII.GetString($bytes, 0, 4) -ne 'DXBC') { throw "Invalid shader $name" }
        $null = $header.Append("static const uint8_t ${name}[] = {" + ($bytes -join ',') + "};`n")
        $rows += "    {L`"$name.cso`", $name, sizeof $name}"
    }
    $null = $header.Append("static const Shader shaders[] = {`n" + ($rows -join ",`n") + "`n};`n")
    [IO.File]::WriteAllText("$app\native\shaders.h", $header.ToString(), [Text.Encoding]::ASCII)

    $commit = if ($env:ISOCAST_BUILD_COMMIT) { $env:ISOCAST_BUILD_COMMIT } else { 'unknown' }
    $number = if ($env:ISOCAST_BUILD_VERSION) { $env:ISOCAST_BUILD_VERSION } else { "$env:ISOCAST_WINDOWS_BUILD_VERSION" }
    # Qualification builds use a four-part file version, e.g. 0.0.18.1.
    if ($commit -cnotmatch '\A[A-Za-z0-9._+-]{1,128}\z' -or $number.Length -gt 32 -or
        $number -cnotmatch '\A(?:[0-9]+(?:\.[0-9]+){0,3})?\z') {
        throw 'Invalid ISOCAST_BUILD_COMMIT or build number'
    }
    $origin = if ($env:ISOCAST_RELEASE_BUILD -or $env:ISOCAST_WINDOWS_BUILD_VERSION) { 'release' } else { 'dev' }
    [IO.File]::WriteAllText("$app\native\build.inc", "`"${commit}:${number}:$origin`"`n", [Text.Encoding]::ASCII)
    $twId = "$env:ISOCAST_BUILD_TWITCH_CLIENT_ID"
    $ytId = "$env:ISOCAST_BUILD_YOUTUBE_CLIENT_ID"
    $kkId = "$env:ISOCAST_BUILD_KICK_CLIENT_ID"
    $ytUrl = "$env:ISOCAST_BUILD_YOUTUBE_TOKEN_URL"
    $kkUrl = "$env:ISOCAST_BUILD_KICK_TOKEN_URL"
    foreach ($cid in @($twId, $ytId, $kkId)) {
        if ($cid -cnotmatch '\A[A-Za-z0-9._:-]{0,256}\z') { throw 'Invalid ISOCAST_BUILD_*_CLIENT_ID' }
    }
    foreach ($turl in @($ytUrl, $kkUrl)) {
        if ($turl -and ($turl.Length -gt 512 -or $turl -cnotmatch '\Ahttps://[A-Za-z0-9._:/-]+\z')) {
            throw 'Invalid ISOCAST_BUILD_*_TOKEN_URL'
        }
    }
    if ($twId -or $ytId -or $kkId -or $ytUrl -or $kkUrl) {
        $oauthText = @(
            'namespace isocastd_core',
            "priv const BUILD_TWITCH_CLIENT_ID: str = `"$twId`"",
            "priv const BUILD_YOUTUBE_CLIENT_ID: str = `"$ytId`"",
            "priv const BUILD_KICK_CLIENT_ID: str = `"$kkId`"",
            "priv const BUILD_YOUTUBE_TOKEN_URL: str = `"$ytUrl`"",
            "priv const BUILD_KICK_TOKEN_URL: str = `"$kkUrl`""
        ) -join "`n"
        [IO.File]::WriteAllText("$work\apps\isocastd-core\account_build.blood", $oauthText + "`n", [Text.Encoding]::ASCII)
    }

    Push-Location -LiteralPath $work
    try {
        $exe = Join-Path $OutDir 'isocastd-blood.exe'
        if (Test-Path -LiteralPath 'package.lock') {
            Invoke-Native -Exe $Blood -Arguments @('pkg', 'fetch') -Label 'isocastd pkg fetch'
        }
        Invoke-Native -Exe $Blood -Arguments @('--all-errors', 'load', '.') -Label 'isocastd load'
        $opt = if ($env:BLOOD_OPT) { $env:BLOOD_OPT } else { '2' }
        $lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'full' }
        Invoke-Native -Exe $Blood -Arguments @('build', '--release', '--opt', $opt, '--lto', $lto, 'isocastd_win.main', '-o', $exe) -Label 'isocastd build'
        Write-Host "Unstripped bytes: $((Get-Item -LiteralPath $exe).Length)"
        $strip = Get-Command llvm-strip.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($strip) { Invoke-Native -Exe $strip.Source -Arguments @($exe) -Label 'isocastd strip' }
        Write-Host "$exe ($((Get-Item -LiteralPath $exe).Length) bytes)"
        if ($Check) {
            foreach ($pkgName in 'isocastd-core', 'isocastd-win') {
                Invoke-Native -Exe $Blood -Arguments @('--all-errors', 'check', $pkgName) -Label "check $pkgName"
                Invoke-Native -Exe $Blood -Arguments @('lint', $pkgName) -Label "lint $pkgName"
            }
        }
        if ($Test) {
            $oldScrub = $env:BLOOD_RT_SCRUB
            $oldNoCache = $env:BLOOD_RT_NOCACHE
            $env:BLOOD_RT_SCRUB = '1'
            $env:BLOOD_RT_NOCACHE = '1'
            try {
                Invoke-Native -Exe $Blood -Arguments @('test', '--engine', 'native', 'isocastd-core', 'isocastd-win') -Label 'isocastd test'
            } finally {
                $env:BLOOD_RT_SCRUB = $oldScrub
                $env:BLOOD_RT_NOCACHE = $oldNoCache
            }
        }
    } finally {
        Pop-Location
    }
} finally {
    $env:BLOOD_CPU = $oldCpu
    $env:BLOOD_TOOLCHAIN = $oldToolchain
    if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
}
