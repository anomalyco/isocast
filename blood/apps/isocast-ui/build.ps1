# Stage only the portable packages used by the window. Platform backends
# from other applications need different native toolchains and lock files.
[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'out'),
    [string]$Blood = 'blood',
    [switch]$Check,
    [switch]$Test
)
$ErrorActionPreference = 'Stop'
# Stamp only the staged native sources. A present but empty override is
# still an override, matching the release app's compile-time checks.
$vars = [Environment]::GetEnvironmentVariables()
$testOnly = $vars['ISOCAST_WINDOWS_UPDATE_TEST'] -ceq '1'
$hasKey = $vars.Contains('ISOCAST_WINDOWS_UPDATE_KEY')
$hasFeed = $vars.Contains('ISOCAST_WINDOWS_APPCAST_URL')
if (-not $testOnly -and ($hasKey -or $hasFeed)) {
    throw 'Update key/feed overrides require ISOCAST_WINDOWS_UPDATE_TEST=1'
}
$version = & "$PSScriptRoot\..\..\product-version.ps1"
$buildVersion = $version
if ($vars.Contains('ISOCAST_WINDOWS_BUILD_VERSION')) { $buildVersion = $vars['ISOCAST_WINDOWS_BUILD_VERSION'] }
foreach ($v in @($version, $buildVersion)) {
    if ($v -cnotmatch '\A[0-9]+(\.[0-9]+){2,3}\z') { throw 'Expected Windows version X.Y.Z or X.Y.Z.N' }
    foreach ($part in $v.Split('.')) {
        $number = [uint16]0
        if (-not [uint16]::TryParse($part, [ref]$number)) { throw 'Windows version component outside 0..65535' }
    }
}
$keyPath = Join-Path $PSScriptRoot '..\..\..\scripts\sparkle\public-ed-key.txt'
$key = [IO.File]::ReadAllLines($keyPath) | Where-Object { $_.Trim() -and -not $_.TrimStart().StartsWith('#') } | Select-Object -First 1
if ($hasKey) { $key = $vars['ISOCAST_WINDOWS_UPDATE_KEY'] }
$feed = 'https://github.com/anomalyco/isocast/releases/latest/download/appcast-windows.xml'
if ($hasFeed) { $feed = $vars['ISOCAST_WINDOWS_APPCAST_URL'] }
if (-not $key -or $key -cnotmatch '\A[A-Za-z0-9+/]{43}=?\z') { throw 'Missing or invalid Ed25519 public key' }
if (-not $feed -or $feed -cmatch '[^\x21-\x7e]|["\\]') { throw 'Invalid update feed characters' }
if ($feed -cnotmatch '\Ahttps://[^/?#@]+(?:[/?#]|\z)') {
    $loopback = [regex]::Match($feed, '\Ahttp://127\.0\.0\.1:([0-9]+)(?:[/?#]|\z)')
    if (-not $testOnly -or -not $loopback.Success -or
        [int]$loopback.Groups[1].Value -lt 1 -or [int]$loopback.Groups[1].Value -gt 65535) {
        throw 'Expected HTTPS update feed or test-only HTTP on 127.0.0.1:PORT'
    }
}
# The allowlists exclude quotes, backslashes and controls. Avoid C11
# trigraphs as well, including in a query string.
$stamp = @(
    ('#define UPDATE_VERSION "{0}"' -f $version)
    ('#define UPDATE_BUILD "{0}"' -f $buildVersion)
    ('#define UPDATE_KEY "{0}"' -f $key)
    ('#define UPDATE_FEED "{0}"' -f $feed.Replace('?', '\?'))
    ('#define UPDATE_TEST {0}' -f [int]$testOnly)
    ('#define UPDATE_OVERRIDE {0}' -f [int]($hasKey -or $hasFeed))
) -join "`n"

$Blood = (Get-Command $Blood -CommandType Application | Select-Object -First 1).Source
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$null = New-Item -ItemType Directory -Path $OutDir -Force
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path
$work = Join-Path ([IO.Path]::GetTempPath()) ('iso-ui-' + [guid]::NewGuid().ToString('N'))
$oldCpu = $env:BLOOD_CPU
$oldTc = $env:BLOOD_TOOLCHAIN
$oldTmp = $env:TMPDIR
$oldScrub = $env:BLOOD_RT_SCRUB
$oldCache = $env:BLOOD_RT_NOCACHE
function Run-Blood {
    $prev = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        & $Blood @args 2>&1 | ForEach-Object { Write-Host ([string]$_) }
        if ($LASTEXITCODE) { throw "Blood failed ($LASTEXITCODE): $args" }
    } finally { $ErrorActionPreference = $prev }
}
try {
    $env:BLOOD_CPU = 'generic'
    $env:BLOOD_TOOLCHAIN = 'local'
    $env:TMPDIR = $work
    $app = Join-Path $work 'apps\isocast-ui'
    $null = New-Item -ItemType Directory -Path "$app\native" -Force
    foreach ($rel in @('audiograph','chat','codec','display','frame','isocast\advisor','isocast\cues',
            'isocast\handoff','isocast\library','isocast\proto','isocast\remote','isocast\templates','layout','mediatime','platform','redact','secrets','slides','srt')) {
        $dir = Join-Path $work "pkg\$rel"
        $null = New-Item -ItemType Directory -Path $dir -Force
        Copy-Item "$root\pkg\$rel\*.blood" $dir
    }
    Copy-Item "$PSScriptRoot\*.blood" $app
    $commit = if ($env:ISOCAST_BUILD_COMMIT) { $env:ISOCAST_BUILD_COMMIT } else { 'unknown' }
    if ($commit -cnotmatch '\A[A-Za-z0-9._+-]{1,64}\z' -or
        ($commit -eq 'unknown' -and ($env:ISOCAST_RELEASE_BUILD -or $env:ISOCAST_WINDOWS_BUILD_VERSION))) {
        throw 'Invalid or missing ISOCAST_BUILD_COMMIT for Hello'
    }
    [IO.File]::WriteAllText("$app\build.blood", "namespace isocast_ui`npub const VERSION: str = `"$version`"`npub const BUILD_COMMIT: str = `"$commit`"`n", [Text.Encoding]::ASCII)
    Copy-Item "$PSScriptRoot\native\*_win.c" "$app\native"
    Copy-Item "$PSScriptRoot\native\update_win.h" "$app\native"
    [IO.File]::WriteAllText("$app\native\update_config_win.h", $stamp + "`n", [Text.Encoding]::ASCII)
    Copy-Item "$PSScriptRoot\package.lock" $work
    [IO.File]::WriteAllText("$work\workspace.blood", 'Workspace { toolchain: "0.0.28", members: ["pkg/**", "apps/*"] }' + "`n")
    Push-Location $work
    try {
        Run-Blood pkg fetch
        # SDK 26100 wchar.h pulls Clang's intrin.h (inline asm), which
        # Blood 0.0.28 rejects in external FFI. Adapt only the fetched,
        # pinned desktop package in this disposable workspace.
        $cache = $env:BLOOD_PKG_CACHE
        if (-not $cache) {
            $base = if ($env:BLOOD_CACHE_DIR) { $env:BLOOD_CACHE_DIR } else { "$env:LOCALAPPDATA\blood\cache" }
            $cache = "$base\v1\pkgs"
        }
        $pin = 'e4e07d8590da911b14f8192064170dc51ec9303924499fd6263daef58aa12a50'
        if (![IO.File]::ReadAllText("$work\package.lock").Contains("blake3:$pin")) { throw 'Review ui.desktop SDK workaround for new pin' }
        $desktop = "$work\pkg\ui-desktop"
        $null = New-Item -ItemType Directory -Path "$desktop\win" -Force
        # Match a fetched dependency: build its Windows library, not its own test suite.
        Copy-Item "$cache\$pin\*.blood", "$cache\$pin\desktop_abi.h" -Exclude '*_tests.blood' -Destination $desktop
        Copy-Item "$cache\$pin\win\desktop_win.c" "$desktop\win"
        $c = "$desktop\win\desktop_win.c"
        $src = [IO.File]::ReadAllText($c).Replace('#include <wchar.h>', '#include <corecrt_wstring.h>')
        $src = $src.Replace("wmemchr(wpath, L'\0', wlen) != NULL", 'wcsnlen(wpath, wlen) != wlen')
        [IO.File]::WriteAllText($c, $src)
        # A local package may not claim the external ui.* namespace.
        foreach ($f in Get-ChildItem "$desktop\*.blood", "$app\main.blood", "$app\package.blood") {
            $text = [IO.File]::ReadAllText($f.FullName).Replace('ui.desktop', 'isocast_desktop')
            $text = $text.Replace('name: "isocast_desktop", source: .Blood, allow_ffi: true', 'name: "isocast_desktop", allow_ffi: true')
            [IO.File]::WriteAllText($f.FullName, $text)
        }
        Run-Blood pkg lock --offline
        Run-Blood --all-errors load .
        if ($Check) {
            Run-Blood --all-errors check isocast-ui
            Run-Blood lint isocast-ui
        }
        $bin = Join-Path $OutDir 'isocast-ui-blood.exe'
        $lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'full' }
        Run-Blood build --release --opt z --lto $lto isocast_ui.main -o $bin
        Copy-Item "$root\..\assets\fonts" -Destination $OutDir -Recurse -Force
        Write-Host "$bin ($((Get-Item $bin).Length) bytes)"
        if ($Test) {
            $env:BLOOD_RT_SCRUB = $null
            $env:BLOOD_RT_NOCACHE = $null
            Run-Blood test --engine native isocast-ui
            $env:BLOOD_RT_SCRUB = '1'
            $env:BLOOD_RT_NOCACHE = '1'
            Run-Blood test --engine native isocast-ui
        }
    } finally { Pop-Location }
} finally {
    $env:BLOOD_CPU = $oldCpu
    $env:BLOOD_TOOLCHAIN = $oldTc
    $env:TMPDIR = $oldTmp
    $env:BLOOD_RT_SCRUB = $oldScrub
    $env:BLOOD_RT_NOCACHE = $oldCache
    if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
}
