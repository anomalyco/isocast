# Package an already-built, locked tree. Unsigned unless explicitly given an
# Authenticode certificate already installed by the release operator. No publishing.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinDir,
    [Parameter(Mandatory)][string]$OutputDir,
    [Parameter(Mandatory)][string]$ToolsDir,
    [Parameter(Mandatory)][string]$CrtDir,
    [string]$Version,
    [string]$CertificateThumbprint,
    [string]$SignToolPath,
    [string]$TimestampUrl,
    [string]$CameraX64,
    [string]$CameraX86,
    [switch]$AllowTestUpdater,
    [string]$BloodDir = $env:ISOCAST_BLOOD_DIR,
    [string]$EngineTarget = $env:ISOCAST_ENGINE_TARGET,
    [string]$AppTarget = $env:ISOCAST_APP_TARGET,
    [string]$CliTarget = $env:ISOCAST_CLI_TARGET,
    [string]$BloodBundle = $env:ISOCAST_BLOOD_BUNDLE
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repo = (Resolve-Path "$PSScriptRoot\..\..").Path
$sign = [bool]$CertificateThumbprint
if ($sign -ne [bool]$SignToolPath -or $sign -ne [bool]$TimestampUrl) { throw 'Signing requires CertificateThumbprint, SignToolPath and TimestampUrl together' }
if (($CameraX64 -or $CameraX86) -and (-not $CameraX64 -or -not $CameraX86 -or -not $sign)) {
    throw 'The optional DirectShow camera requires CameraX64, CameraX86 and production Authenticode signing together'
}
if ($sign) {
    if ($CertificateThumbprint -notmatch '^[0-9a-fA-F]{40}$') { throw 'CertificateThumbprint must be the 40-digit SHA-1 certificate identifier' }
    if ($TimestampUrl -notmatch '^https://[^\s"@]+$') { throw 'TimestampUrl must be HTTPS without credentials' }
    $SignToolPath = (Resolve-Path $SignToolPath).Path
}
function Assert-Signature([string]$Path) {
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Thumbprint -ne $CertificateThumbprint -or -not $signature.TimeStamperCertificate) {
        throw "Expected timestamped Authenticode signature was not valid: $Path"
    }
}
$BinDir = (Resolve-Path $BinDir).Path
$CrtDir = (Resolve-Path $CrtDir).Path
if ($env:ISOCAST_RELEASE_PAYLOAD -eq 'blood' -and -not $BloodDir) { $BloodDir = $BinDir }
if (-not $EngineTarget) { $EngineTarget = 'isocastd' }
if (-not $AppTarget) { $AppTarget = 'isocast-rune' }
if (-not $CliTarget) { $CliTarget = 'isocast' }
if (-not $BloodBundle) { $BloodBundle = '0' }
if ($EngineTarget -cnotin 'isocastd', 'isocastd-blood') { throw 'ISOCAST_ENGINE_TARGET must be isocastd or isocastd-blood' }
if ($AppTarget -cnotin 'isocast-rune', 'isocast-ui-blood') { throw 'ISOCAST_APP_TARGET must be isocast-rune or isocast-ui-blood' }
if ($CliTarget -cnotin 'isocast', 'isocast-ctl') { throw 'ISOCAST_CLI_TARGET must be isocast or isocast-ctl' }
if ($CliTarget -eq 'isocast-ctl' -and $BloodBundle -ne '1') { throw 'isocast-ctl requires ISOCAST_BLOOD_BUNDLE=1 (isocast-mcp and isocast-run)' }
if ($BloodBundle -cnotin '0', '1') { throw 'ISOCAST_BLOOD_BUNDLE must be 0 or 1' }
if ($env:ISOCAST_RELEASE_PAYLOAD -eq 'blood' -and
    ($EngineTarget -cne 'isocastd-blood' -or $AppTarget -cne 'isocast-ui-blood' -or
     $CliTarget -cne 'isocast-ctl' -or $BloodBundle -cne '1')) { throw 'Incomplete Blood release selectors' }
if ($EngineTarget -eq 'isocastd-blood' -or $AppTarget -eq 'isocast-ui-blood' -or $CliTarget -eq 'isocast-ctl' -or $BloodBundle -eq '1') {
    if (-not $BloodDir) { throw 'Set ISOCAST_BLOOD_DIR or -BloodDir to the Blood build output' }
    $BloodDir = (Resolve-Path -LiteralPath $BloodDir).Path
}
# Payload name -> source path. The app is installed as isocast-ui.exe: the
# shortcut, the updater and rollback all start it by that name.
# isocastd starts its capture, browser and VST3 helpers from its own folder.
$executables = [ordered]@{
    'isocast.exe' = "$BinDir\isocast.exe"
    'isocastd.exe' = "$BinDir\isocastd.exe"
    'isocast-ui.exe' = "$BinDir\isocast-rune.exe"
    'isocast-capture.exe' = "$BinDir\isocast-capture.exe"
    'isocast-browser.exe' = "$BinDir\isocast-browser.exe"
    'isocast-vst3.exe' = "$BinDir\isocast-vst3.exe"
}
if ($EngineTarget -eq 'isocastd-blood') { $executables['isocastd.exe'] = "$BloodDir\$EngineTarget.exe" }
if ($env:ISOCAST_RELEASE_PAYLOAD -eq 'blood') {
    # Capture is in-process. Resolve the two out-of-process helpers only
    # from this build; never fall back to a stale Cargo executable.
    $executables.Remove('isocast-capture.exe')
    $executables['isocast-browser.exe'] = "$BloodDir\isocast-browser.exe"
    $executables['isocast-vst3.exe'] = "$BloodDir\isocast-vst3.exe"
}
if ($CliTarget -eq 'isocast-ctl') { $executables['isocast.exe'] = "$BloodDir\$CliTarget.exe" }
if ($BloodBundle -eq '1') {
    $executables['isocast-mcp.exe'] = "$BloodDir\isocast-mcp.exe"
    $executables['isocast-run.exe'] = "$BloodDir\isocast-run.exe"
    $executables['isocast-projector.exe'] = "$BloodDir\isocast-projector.exe"
}
$bundleFonts = ($AppTarget -eq 'isocast-ui-blood' -or $EngineTarget -eq 'isocastd-blood')
if ($AppTarget -eq 'isocast-ui-blood') {
    $executables['isocast-ui.exe'] = "$BloodDir\$AppTarget.exe"
}
if ($bundleFonts) {
    $requiredFonts = @(
        'MonaSans-Regular.ttf', 'MonaSans-Light.ttf', 'MonaSans-Medium.ttf',
        'MonaSans-SemiBold.ttf', 'HubotSans-Medium.ttf', 'MartianMono-ExtraLight.ttf'
    )
    $fontDir = "$BloodDir\fonts"
    $missingBuild = @($requiredFonts | Where-Object {
        $p = Join-Path $fontDir $_
        -not (Test-Path -LiteralPath $p -PathType Leaf) -or (Get-Item -LiteralPath $p).Length -le 0
    })
    if ($missingBuild.Count -gt 0) { $fontDir = "$repo\assets\fonts" }
    $missing = @($requiredFonts | Where-Object {
        $p = Join-Path $fontDir $_
        -not (Test-Path -LiteralPath $p -PathType Leaf) -or (Get-Item -LiteralPath $p).Length -le 0
    })
    if ($missing.Count -gt 0) { throw "Missing bundled fonts in ${fontDir}: $($missing -join ', ')" }
    $fonts = @(Get-ChildItem -LiteralPath $fontDir -File | Where-Object { $_.Extension -eq '.ttf' -or $_.Name -like 'LICENSE-*' })
}
foreach ($source in $executables.Values) {
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { throw "Missing executable: $source" }
    if ((Get-Item -LiteralPath $source).Length -le 0) { throw "Empty executable: $source" }
}
if (-not (Test-Path "$CrtDir\vcruntime140.dll")) { throw 'CrtDir must be the x64 Microsoft Visual C++ redistributable CRT directory' }
if (Test-Path $OutputDir) { throw 'OutputDir must not exist; keep each package build separate' }
$OutputDir = (New-Item -ItemType Directory $OutputDir).FullName
$ToolsDir = (New-Item -ItemType Directory -Force $ToolsDir).FullName
$payload = (New-Item -ItemType Directory "$OutputDir\payload").FullName

# Inno Setup's licence permits this qualification without a purchase. Pin the
# compiler and its digest, rather than trusting the runner's preinstalled copy.
$innoVersion = '7.1.0'
$innoHash = '0362a383ed217d4c4239b5933866dd96d3eb2102737da92f80f6057a4b40df2f'
$installer = "$ToolsDir\innosetup-$innoVersion-x64.exe"
if (-not (Test-Path $installer)) {
    Invoke-WebRequest "https://github.com/jrsoftware/issrc/releases/download/is-7_1_0/innosetup-$innoVersion-x64.exe" -OutFile $installer -UseBasicParsing
}
if ((Get-FileHash $installer -Algorithm SHA256).Hash -ne $innoHash) { throw 'Inno Setup download SHA-256 mismatch' }
$compilerDir = "$ToolsDir\inno-$innoVersion"
if (-not (Test-Path "$compilerDir\ISCC.exe")) {
    $process = Start-Process $installer -ArgumentList @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/CURRENTUSER', ('/DIR="{0}"' -f $compilerDir)) -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "Inno Setup compiler installation failed: $($process.ExitCode)" }
}
foreach ($name in $executables.Keys) {
    Copy-Item -LiteralPath $executables[$name] -Destination "$payload\$name"
}
if ($bundleFonts) {
    New-Item -ItemType Directory "$payload\fonts" | Out-Null
    foreach ($font in $fonts) { Copy-Item -LiteralPath $font.FullName -Destination "$payload\fonts" }
}
# App-local CRT avoids the machine-wide redistributable's admin prompt.
Copy-Item "$CrtDir\*.dll" $payload
& "$PSScriptRoot\stage-dxc.ps1" -Destination $payload -ToolsDir $ToolsDir
. "$PSScriptRoot\winsparkle.ps1"
$sparkle = Get-WinSparkle $ToolsDir
Copy-Item "$sparkle\x64\Release\WinSparkle.dll", "$sparkle\bin\winsparkle-tool.exe" $payload
Copy-Item "$sparkle\COPYING" "$payload\LICENSE-WinSparkle"
Copy-Item "$sparkle\COPYING.expat" "$payload\LICENSE-WinSparkle-expat"
Copy-Item "$sparkle\isocast-build.json" "$payload\WinSparkle-build.json"
# Read trust/build metadata from the actual packaged executable, not a writable
# config file. This path initializes neither the GUI nor the updater/network.
# isocast-ui.exe is a GUI program (no console window), so PowerShell's `&`
# would neither wait for it nor set its exit code: start it explicitly.
$infoFile = "$OutputDir\update-info.json"
$infoRun = Start-Process "$payload\isocast-ui.exe" -ArgumentList '--update-info' -NoNewWindow -Wait -PassThru -RedirectStandardOutput $infoFile
if ($infoRun.ExitCode -ne 0) { throw 'Packaged app cannot report its update identity' }
$info = Get-Content -Raw -LiteralPath $infoFile | ConvertFrom-Json
Remove-Item -LiteralPath $infoFile
if ($Version -and $Version -cne $info.build_version) { throw 'Version must match the build version embedded in the app' }
$Version = $info.build_version
if ($Version -notmatch '^\d+\.\d+\.\d+(\.\d+)?$') { throw 'App build version must be X.Y.Z or X.Y.Z.N' }
if ($info.test_only) {
    if ($sign) { throw 'A test-key/feed build cannot enter the production signing path' }
    if (-not $AllowTestUpdater) { throw 'A test-key/feed build requires -AllowTestUpdater (never use for a release)' }
}
$signTargets = @($executables.Keys)
# Source-built WinSparkle binaries carry no upstream Authenticode signature;
# sign them alongside Isocast's executables before package.json hashes them.
foreach ($name in @('WinSparkle.dll', 'winsparkle-tool.exe')) {
    if (Test-Path -LiteralPath "$payload\$name" -PathType Leaf) {
        $signTargets += $name
    }
}
if ($CameraX64) {
    # Only stage the pair. Registration is an explicit per-user camera
    # action, never part of setup, an update, or starting a recording.
    function Stage-Camera([string]$Source, [string]$Name, [string]$Machine) {
        $dest = Join-Path $payload $Name
        Copy-Item -LiteralPath $Source -Destination $dest
        # Both filters run inside other applications, which cannot depend on
        # the app-local CRT. Build each MSVC target with +crt-static.
        $image = & dumpbin.exe /nologo /headers /exports /dependents $dest | Out-String
        if ($LASTEXITCODE -ne 0 -or $image -notmatch "(?im)^\s*$Machine\s+machine\b" -or
            $image -notmatch '(?im)^\s*DLL\s*$') { throw "Wrong DirectShow DLL architecture: $Name" }
        foreach ($export in 'DllGetClassObject','DllCanUnloadNow','DllRegisterServer','DllUnregisterServer') {
            if ($image -notmatch "(?im)^\s*\d+\s+[0-9a-f]+\s+[0-9a-f]+\s+$export(?:\s|$)") {
                throw "Missing DirectShow export $export in $Name"
            }
        }
        if ($image -match '(?im)^\s*(vcruntime|msvcp|concrt)\d+[^\\\r\n]*\.dll\s*$') {
            throw "DirectShow DLL needs a non-system C++ runtime: $Name"
        }
    }
    Stage-Camera $CameraX64 'isocast-camera-x64.dll' '8664'
    Stage-Camera $CameraX86 'isocast-camera-x86.dll' '14C'
    $signTargets += @('isocast-camera-x64.dll', 'isocast-camera-x86.dll')
}
if ($sign) {
    foreach ($name in $signTargets) {
        & $SignToolPath sign /fd SHA256 /td SHA256 /tr $TimestampUrl /sha1 $CertificateThumbprint "$payload\$name"
        if ($LASTEXITCODE -ne 0) { throw "Authenticode signing failed: $name" }
        Assert-Signature "$payload\$name"
    }
}
foreach ($name in @('LICENSE-MIT', 'LICENSE-APACHE', 'THIRD_PARTY_NOTICES')) {
    Copy-Item "$repo\$name" $payload
}
if ($env:ISOCAST_RELEASE_PAYLOAD -eq 'blood') {
    Copy-Item -LiteralPath "$repo\blood\apps\isocast-browser-win\LICENSE-WebView2" -Destination "$payload\LICENSE-WebView2"
    Copy-Item -LiteralPath "$repo\blood\apps\isocastd-win\LICENSE-libopus" -Destination "$payload\LICENSE-libopus"
}
$files = @(Get-ChildItem $payload -File | Sort-Object Name | ForEach-Object {
    [ordered]@{ name=$_.Name; bytes=$_.Length; sha256=(Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant() }
})
if ($bundleFonts) {
    $files += @(Get-ChildItem -LiteralPath "$payload\fonts" -File | Sort-Object Name | ForEach-Object {
        [ordered]@{ name="fonts/$($_.Name)"; bytes=$_.Length; sha256=(Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant() }
    })
}
$metadata = [ordered]@{
    version=$Version
    app_target=$AppTarget
    architecture='x64'
    signed=$sign
    certificate_thumbprint=$CertificateThumbprint
    updater=$info
    winsparkle_version='0.9.4'
    winsparkle_patch_sha256=(Get-FileHash "$PSScriptRoot\winsparkle-download.patch" -Algorithm SHA256).Hash.ToLowerInvariant()
    winsparkle_source_build=$true
    compiler="Inno Setup $innoVersion"
    compiler_download_sha256=$innoHash
    files=$files
}
if ($EngineTarget -ne 'isocastd') { $metadata['engine_target'] = $EngineTarget }
if ($CliTarget -ne 'isocast') { $metadata['cli_target'] = $CliTarget }
$metadata | ConvertTo-Json -Depth 4 | Set-Content "$payload\package.json" -Encoding UTF8
# Ship the exact same signed-or-unsigned payload loose and in the installer.
$portable = "$OutputDir\Isocast-$Version-windows-x64-portable.zip"
Compress-Archive -Path "$payload\*" -DestinationPath $portable
$portableHash = (Get-FileHash $portable -Algorithm SHA256).Hash.ToLowerInvariant()
[IO.File]::WriteAllText("$portable.sha256", "$portableHash  $([IO.Path]::GetFileName($portable))`n", [Text.Encoding]::ASCII)
$arguments = @("/DAppVersion=$Version", "/DPayloadDir=$payload", "/DOutputDir=$OutputDir", "/DIconFile=$repo\crates\isocast-rune\windows\isocast.ico")
if ($bundleFonts) { $arguments += '/DBundledFonts=1' }
if ($sign) {
    # Inno's $q/$f placeholders quote both executable and signing input. It
    # signs the generated uninstaller as well as Setup, before our final hash.
    $command = '$q' + $SignToolPath + '$q sign /fd SHA256 /td SHA256 /tr $q' + $TimestampUrl + '$q /sha1 ' + $CertificateThumbprint + ' $f'
    $arguments += @('/DSignArtifacts=1', "/SIsocast=$command")
}
& "$compilerDir\ISCC.exe" @arguments "$PSScriptRoot\installer.iss"
if ($LASTEXITCODE -ne 0) { throw 'Installer compilation failed' }
$setup = "$OutputDir\Isocast-$Version-windows-x64-setup.exe"
if ($sign) { Assert-Signature $setup }
$hash = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLowerInvariant()
[IO.File]::WriteAllText("$setup.sha256", "$hash  $([IO.Path]::GetFileName($setup))`n", [Text.Encoding]::ASCII)
Write-Output "Installer (Authenticode signed: $sign; test-only updater: $($info.test_only)): $setup"
Write-Output "SHA-256: $hash"
