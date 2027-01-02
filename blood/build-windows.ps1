# Build, check, and test the Windows-supported optional Blood v0.0.28 tracks
# under blood/. Compatible with Windows PowerShell 5.1 and PowerShell 7+.
# Nothing in Cargo depends on this script.
[CmdletBinding()]
param(
    [string]$OutDir = '',
    [string]$Blood = '',
    [string]$BloodSrc = '',
    [string]$DbDir = '',
    [string]$CacheDir = '',
    [string]$Python = '',
    [string[]]$Only = @(),
    [switch]$Test,
    [switch]$Check,
    [switch]$WithVerify
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$PinnedRev = 'c3b7430d145ebedb7248e0b92a86780d14c8c211' # anomalyco/blood tag v0.0.28
$BloodDir = $PSScriptRoot
$DefaultTracks = @('pkg', 'isocastd', 'isocast-ui', 'isocast-browser', 'isocast-browser-linux', 'isocast-media', 'isocast-vst2', 'isocast-vst3', 'isocast-run', 'sdk', 'chat-hud', 'ctl', 'flac', 'log-relay', 'mcp', 'deck', 'gain-wasm', 'projector', 'take-qa', 'verify')
$ValidNames = 'pkg, isocastd, isocast-ui, isocast-browser, isocast-browser-linux, isocast-media, isocast-vst2, isocast-vst3, isocast-run, sdk, chat-hud, ctl, flac, log-relay, mcp, plugins, deck, gain-wasm, projector, take-qa, verify'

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
        throw "command failed (exit $rc): $what"
    }
}

function Invoke-NativeCapture {
    param(
        [Parameter(Mandatory = $true)][string]$Exe,
        [string[]]$Arguments = @()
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
    return [pscustomobject]@{
        ExitCode = $rc
        Lines    = @($out | ForEach-Object { [string]$_ })
    }
}

function Resolve-FullPath {
    param([Parameter(Mandatory = $true)][string]$Path)
    return [IO.Path]::GetFullPath((Join-Path (Get-Location).Path $Path))
}

function Resolve-BloodExe {
    param([string]$Requested)
    $cand = $Requested
    if (-not $cand -and $env:BLOOD_BIN) { $cand = $env:BLOOD_BIN }
    if (-not $cand -and $env:BLOOD) { $cand = $env:BLOOD }
    if (-not $cand) {
        # The release zip keeps the sealed std-store under share\blood next
        # to bin. Leave the layout intact so blood.exe can resolve it.
        $version = (Get-Content -LiteralPath (Join-Path $BloodDir '.blood-version') -Raw).Trim()
        $toolchain = Join-Path (Split-Path -Parent $BloodDir) ".toolchain\blood-$version"
        $localExe = Join-Path $toolchain 'bin\blood.exe'
        if (Test-Path -LiteralPath $localExe -PathType Leaf) {
            if (-not (Test-Path -LiteralPath (Join-Path $toolchain 'share\blood\std-store\sysroot.k2') -PathType Leaf)) {
                throw "Missing sealed std-store in $toolchain"
            }
            $cand = $localExe
        }
    }
    if (-not $cand) { $cand = 'blood' }
    if ($cand.IndexOfAny([char[]]@('\', '/')) -ge 0) {
        $full = if ([IO.Path]::IsPathRooted($cand)) { [IO.Path]::GetFullPath($cand) } else { Resolve-FullPath $cand }
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
            throw "Blood executable not found: $full"
        }
        return $full
    }
    $cmd = Get-Command $cand -CommandType Application -ErrorAction SilentlyContinue
    if (-not $cmd) {
        throw "Blood executable not found on PATH: $cand"
    }
    return @($cmd)[0].Source
}

function Resolve-ClangExe {
    if ($env:BLOOD_CC) {
        if (-not (Test-Path -LiteralPath $env:BLOOD_CC -PathType Leaf)) {
            throw "BLOOD_CC does not exist: $($env:BLOOD_CC)"
        }
        return [IO.Path]::GetFullPath($env:BLOOD_CC)
    }
    $cmd = Get-Command 'clang.exe' -CommandType Application -ErrorAction SilentlyContinue
    if ($cmd) {
        $src = @($cmd)[0].Source
        $lld = Join-Path (Split-Path -Parent $src) 'lld-link.exe'
        if (Test-Path -LiteralPath $lld -PathType Leaf) {
            return $src
        }
    }
    $candidates = New-Object System.Collections.Generic.List[string]
    $pf86 = ${env:ProgramFiles(x86)}
    if ($pf86) {
        $vswhere = Join-Path (Join-Path (Join-Path $pf86 'Microsoft Visual Studio') 'Installer') 'vswhere.exe'
        if (Test-Path -LiteralPath $vswhere -PathType Leaf) {
            $res = Invoke-NativeCapture -Exe $vswhere -Arguments @('-latest', '-products', '*', '-property', 'installationPath')
            if ($res.ExitCode -eq 0) {
                foreach ($line in $res.Lines) {
                    $inst = $line.Trim()
                    if ($inst) {
                        $vsLlvm = Join-Path (Join-Path (Join-Path (Join-Path (Join-Path $inst 'VC') 'Tools') 'Llvm') 'x64') 'bin'
                        $candidates.Add((Join-Path $vsLlvm 'clang.exe'))
                    }
                }
            }
        }
    }
    if ($env:ProgramFiles) {
        $candidates.Add((Join-Path (Join-Path (Join-Path $env:ProgramFiles 'LLVM') 'bin') 'clang.exe'))
    }
    $best = ''
    $bestVer = [version]'0.0.0'
    foreach ($c in $candidates) {
        if (-not (Test-Path -LiteralPath $c -PathType Leaf)) { continue }
        $lld = Join-Path (Split-Path -Parent $c) 'lld-link.exe'
        if (-not (Test-Path -LiteralPath $lld -PathType Leaf)) { continue }
        $vr = Invoke-NativeCapture -Exe $c -Arguments @('--version')
        if ($vr.ExitCode -ne 0) { continue }
        $ver = [version]'0.0.1'
        foreach ($line in $vr.Lines) {
            if ($line -match 'clang version (\d+\.\d+\.\d+)') {
                $ver = [version]$Matches[1]
                break
            }
        }
        if (-not $best -or $ver -gt $bestVer) {
            $best = $c
            $bestVer = $ver
        }
    }
    if (-not $best) {
        throw 'clang.exe (with sibling lld-link.exe) not found; set BLOOD_CC or install LLVM 16+'
    }
    return $best
}

function Resolve-WasmLd {
    param([string]$ClangExe)
    if ($env:BLOOD_WASM_LD) {
        if (Test-Path -LiteralPath $env:BLOOD_WASM_LD -PathType Leaf) {
            return [IO.Path]::GetFullPath($env:BLOOD_WASM_LD)
        }
        throw "BLOOD_WASM_LD does not exist: $($env:BLOOD_WASM_LD)"
    }
    $sib = Join-Path (Split-Path -Parent $ClangExe) 'wasm-ld.exe'
    if (Test-Path -LiteralPath $sib -PathType Leaf) { return $sib }
    $cmd = Get-Command 'wasm-ld.exe' -CommandType Application -ErrorAction SilentlyContinue
    if ($cmd) { return @($cmd)[0].Source }
    if ($env:ProgramFiles) {
        $pf = Join-Path (Join-Path (Join-Path $env:ProgramFiles 'LLVM') 'bin') 'wasm-ld.exe'
        if (Test-Path -LiteralPath $pf -PathType Leaf) { return $pf }
    }
    if ($env:USERPROFILE) {
        $tcRoot = Join-Path (Join-Path $env:USERPROFILE '.rustup') 'toolchains'
        if (Test-Path -LiteralPath $tcRoot -PathType Container) {
            $hits = @(Get-ChildItem -Path (Join-Path $tcRoot '*\lib\rustlib\*\bin\gcc-ld\wasm-ld.exe') -File -ErrorAction SilentlyContinue)
            if ($hits.Count -gt 0) { return $hits[0].FullName }
        }
    }
    return ''
}

function Resolve-PythonExe {
    param([string]$Requested)
    $names = @()
    if ($Requested) { $names += $Requested }
    elseif ($env:PYTHON) { $names += $env:PYTHON }
    else { $names += @('python', 'python3', 'py') }
    foreach ($n in $names) {
        if ($n.IndexOfAny([char[]]@('\', '/')) -ge 0) {
            $full = if ([IO.Path]::IsPathRooted($n)) { [IO.Path]::GetFullPath($n) } else { Resolve-FullPath $n }
            if (Test-Path -LiteralPath $full -PathType Leaf) { return $full }
            continue
        }
        $cmds = @(Get-Command $n -CommandType Application -ErrorAction SilentlyContinue)
        foreach ($c in $cmds) {
            if ($c.Source -match '\\WindowsApps\\') { continue }
            $vr = Invoke-NativeCapture -Exe $c.Source -Arguments @('--version')
            if ($vr.ExitCode -eq 0) { return $c.Source }
        }
    }
    throw 'Python 3 not found for blood/mcp/gen_openrpc.py --check; pass -Python or set PYTHON'
}

function Read-ChecksumManifest {
    param([Parameter(Mandatory = $true)][string]$SumsPath)
    $entries = New-Object System.Collections.Generic.List[object]
    foreach ($raw in [IO.File]::ReadAllLines($SumsPath)) {
        $line = $raw.Trim()
        if (-not $line) { continue }
        if ($line -notmatch '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            throw "malformed checksum line in ${SumsPath}: $line"
        }
        $hash = $Matches[1].ToLowerInvariant()
        $rel = $Matches[2].Trim()
        if ($rel.IndexOf([char]0) -ge 0 -or $rel.StartsWith('/') -or $rel.Contains('\') -or $rel.Contains(':')) {
            throw "unsafe path in ${SumsPath}: $rel"
        }
        foreach ($seg in $rel.Split('/')) {
            if (-not $seg -or $seg -eq '.' -or $seg -eq '..') {
                throw "unsafe path segment in ${SumsPath}: $rel"
            }
        }
        $entries.Add([pscustomobject]@{ Hash = $hash; Rel = $rel })
    }
    return $entries.ToArray()
}

function Test-ChecksumDir {
    param(
        [Parameter(Mandatory = $true)][string]$Dir,
        [Parameter(Mandatory = $true)][object[]]$Entries
    )
    if (-not (Test-Path -LiteralPath $Dir -PathType Container)) { return $false }
    foreach ($e in $Entries) {
        $target = Join-Path $Dir ($e.Rel -replace '/', '\')
        if (-not (Test-Path -LiteralPath $target -PathType Leaf)) { return $false }
        $got = (Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($got -ne $e.Hash) { return $false }
    }
    return $true
}

function Ensure-StagedPkg {
    param(
        [Parameter(Mandatory = $true)][string]$DestDir,
        [Parameter(Mandatory = $true)][string]$SumsPath,
        [Parameter(Mandatory = $true)][string]$PkgSubdir,
        [string]$FromSrc,
        [Parameter(Mandatory = $true)][string]$Label
    )
    $entries = @(Read-ChecksumManifest -SumsPath $SumsPath)
    if (Test-ChecksumDir -Dir $DestDir -Entries $entries) {
        Write-Host "  $Label already staged and verified (v0.0.28 $PinnedRev)"
        return
    }
    $parent = Split-Path -Parent $DestDir
    New-Item -ItemType Directory -Force -Path $parent | Out-Null
    $stage = Join-Path $parent ('.pkg-stage-' + [Guid]::NewGuid().ToString('N').Substring(0, 8))
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    try {
        if ($FromSrc) {
            foreach ($e in $entries) {
                $dst = Join-Path $stage ($e.Rel -replace '/', '\')
                New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dst) | Out-Null
                if ($e.Rel -eq 'LICENSE') {
                    $src = Join-Path $FromSrc 'LICENSE'
                } else {
                    $pkgRoot = Join-Path $FromSrc ($PkgSubdir -replace '/', '\')
                    $src = Join-Path $pkgRoot ($e.Rel -replace '/', '\')
                }
                Copy-Item -LiteralPath $src -Destination $dst -Force
            }
        } else {
            [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
            $prevProg = $ProgressPreference
            $ProgressPreference = 'SilentlyContinue'
            try {
                foreach ($e in $entries) {
                    $dst = Join-Path $stage ($e.Rel -replace '/', '\')
                    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dst) | Out-Null
                    $url = if ($e.Rel -eq 'LICENSE') {
                        "https://raw.githubusercontent.com/anomalyco/blood/$PinnedRev/LICENSE"
                    } else {
                        "https://raw.githubusercontent.com/anomalyco/blood/$PinnedRev/$PkgSubdir/$($e.Rel)"
                    }
                    Invoke-WebRequest -Uri $url -OutFile $dst -UseBasicParsing -TimeoutSec 30
                }
            } finally {
                $ProgressPreference = $prevProg
            }
        }
        if (-not (Test-ChecksumDir -Dir $stage -Entries $entries)) {
            throw "SHA-256 verification failed while staging $Label"
        }
        if (Test-Path -LiteralPath $DestDir) {
            Remove-Item -LiteralPath $DestDir -Recurse -Force
        }
        Move-Item -LiteralPath $stage -Destination $DestDir
        Write-Host "  staged and verified $Label (v0.0.28 $PinnedRev)"
    } finally {
        if (Test-Path -LiteralPath $stage) {
            Remove-Item -LiteralPath $stage -Recurse -Force
        }
    }
}

$selected = New-Object System.Collections.Generic.List[string]
function Add-Track {
    param([string]$Name)
    if (-not $selected.Contains($Name)) { $selected.Add($Name) }
}
foreach ($raw in $Only) {
    foreach ($item in ($raw -split ',')) {
        $t = $item.Trim()
        if (-not $t) { continue }
        switch ($t) {
            { $_ -in @('pkg', 'isocastd', 'isocast-ui', 'isocast-browser', 'isocast-browser-linux', 'isocast-media', 'isocast-vst2', 'isocast-vst3', 'isocast-run', 'sdk', 'chat-hud', 'ctl', 'flac', 'log-relay', 'mcp', 'projector', 'take-qa', 'verify') } { Add-Track $t }
            'isocast-browser-win' { Add-Track 'isocast-browser' }
            { $_ -in @('deck', 'plugins/deck') } { Add-Track 'deck' }
            { $_ -in @('gain-wasm', 'plugins/gain-wasm') } { Add-Track 'gain-wasm' }
            'plugins' { Add-Track 'deck'; Add-Track 'gain-wasm' }
            default { throw "unknown -Only track '$t' (valid: $ValidNames)" }
        }
    }
}
$tracks = if ($selected.Count -gt 0) { $selected.ToArray() } else { $DefaultTracks }

$helpers = @{
    'isocast-browser' = 'apps\isocast-browser-win\build.ps1'
    'isocast-vst3' = 'apps\isocast-vst3\build.ps1'
}
$missing = @($helpers.Keys | Where-Object {
    $selected.Contains($_) -and -not (Test-Path -LiteralPath (Join-Path $BloodDir $helpers[$_]) -PathType Leaf)
})
if ($missing.Count) { throw "Missing required Windows Blood helper builds: $($missing -join ', ')" }
if ($env:ISOCAST_RELEASE_PAYLOAD -eq 'blood') {
    if ($env:ISOCAST_BUILD_COMMIT -cnotmatch '^[0-9a-f]{40}$' -or
        $env:ISOCAST_BUILD_COMMIT -cne (git -C $BloodDir rev-parse HEAD)) {
        throw 'ISOCAST_BUILD_COMMIT must match the checkout'
    }
}

if (-not $BloodSrc -and $env:BLOOD_SRC) { $BloodSrc = $env:BLOOD_SRC }
if ($BloodSrc) {
    $BloodSrc = if ([IO.Path]::IsPathRooted($BloodSrc)) { [IO.Path]::GetFullPath($BloodSrc) } else { Resolve-FullPath $BloodSrc }
    if (-not (Test-Path -LiteralPath $BloodSrc -PathType Container)) {
        throw "BloodSrc is not a directory: $BloodSrc"
    }
}
if ($OutDir) {
    $OutDir = if ([IO.Path]::IsPathRooted($OutDir)) { [IO.Path]::GetFullPath($OutDir) } else { Resolve-FullPath $OutDir }
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
}

$bloodExe = Resolve-BloodExe -Requested $Blood
$clangExe = Resolve-ClangExe
$clangBin = Split-Path -Parent $clangExe

$scratch = Join-Path ([IO.Path]::GetTempPath()) ('iso-blood-win-' + [Guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Force -Path $scratch | Out-Null

$dbRoot = if ($DbDir) {
    if ([IO.Path]::IsPathRooted($DbDir)) { [IO.Path]::GetFullPath($DbDir) } else { Resolve-FullPath $DbDir }
} else {
    Join-Path $scratch 'db'
}
New-Item -ItemType Directory -Force -Path $dbRoot | Out-Null

$prevCc = $env:BLOOD_CC
$prevCpu = $env:BLOOD_CPU
$prevCache = $env:BLOOD_CACHE_DIR
$prevPath = $env:PATH
$prevWasmLd = $env:BLOOD_WASM_LD
$prevScrub = $env:BLOOD_RT_SCRUB
$prevNoCache = $env:BLOOD_RT_NOCACHE

$env:BLOOD_CC = $clangExe
if ($CacheDir) {
    $env:BLOOD_CACHE_DIR = if ([IO.Path]::IsPathRooted($CacheDir)) { [IO.Path]::GetFullPath($CacheDir) } else { Resolve-FullPath $CacheDir }
} elseif (-not $env:BLOOD_CACHE_DIR) {
    $env:BLOOD_CACHE_DIR = Join-Path $scratch 'cache'
}
New-Item -ItemType Directory -Force -Path $env:BLOOD_CACHE_DIR | Out-Null
$env:PATH = "$clangBin;$env:PATH"

$ran = New-Object System.Collections.Generic.List[string]
$skipped = New-Object System.Collections.Generic.List[string]
$installed = New-Object System.Collections.Generic.List[string]

function Note-Skip {
    param([string]$Name, [string]$Reason)
    Write-Host "==> [$Name] skipped: $Reason"
    $skipped.Add("$Name ($Reason)")
}

function Install-Artifact {
    param([string]$Src, [string]$DstDir)
    New-Item -ItemType Directory -Force -Path $DstDir | Out-Null
    $name = Split-Path -Leaf $Src
    $dst = Join-Path $DstDir $name
    if ([IO.Path]::GetFullPath($Src) -ne [IO.Path]::GetFullPath($dst)) {
        Copy-Item -LiteralPath $Src -Destination $dst -Force
    }
    if ($OutDir -and ([IO.Path]::GetFullPath($DstDir) -eq $OutDir)) {
        $installed.Add($name)
    }
}

function Invoke-BloodTest {
    param([string]$Db, [string[]]$ExtraArgs, [string]$Label)
    $env:BLOOD_RT_SCRUB = '1'
    $env:BLOOD_RT_NOCACHE = '1'
    try {
        $argsList = @('--db', $Db, 'test', '--engine', 'native') + $ExtraArgs
        Invoke-Native -Exe $bloodExe -Arguments $argsList -Label $Label
    } finally {
        $env:BLOOD_RT_SCRUB = $prevScrub
        $env:BLOOD_RT_NOCACHE = $prevNoCache
    }
}

try {
    if (-not $env:BLOOD_CPU) { $env:BLOOD_CPU = 'generic' }
    $verRes = Invoke-NativeCapture -Exe $bloodExe -Arguments @('--version')
    if ($verRes.ExitCode -ne 0) {
        throw "failed to run $bloodExe --version (exit $($verRes.ExitCode))"
    }
    $verLine = if ($verRes.Lines.Count -gt 0) { $verRes.Lines[0] } else { 'unknown' }
    if (-not $verLine.StartsWith('blood 0.0.28 (#905363dd,')) {
        throw "Expected Blood v0.0.28 (#905363dd), got $verLine"
    }
    Write-Host "==> blood: $verLine"
    Write-Host "==> clang: $clangExe"

    foreach ($track in $tracks) {
        switch ($track) {
            'chat-hud' { Note-Skip 'chat-hud' 'macOS-only'; continue }

            'projector' {
                Write-Host '==> [projector]'
                $dir = Join-Path $BloodDir 'projector'
                $db = Join-Path $dbRoot 'projector'
                $opt = if ($env:BLOOD_OPT) { $env:BLOOD_OPT } else { '3' }
                $lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'full' }
                $dst = if ($OutDir) { $OutDir } else { Join-Path $dir 'out' }
                $built = Join-Path (Join-Path $scratch 'projector') 'isocast-projector.exe'
                New-Item -ItemType Directory -Force -Path (Split-Path -Parent $built) | Out-Null
                Push-Location -LiteralPath $dir
                try {
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'load', '.') -Label 'projector load'
                    if ($Check) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'check', '.') -Label 'projector check'
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', '--dead', '--entry', 'projector.main') -Label 'projector lint'
                    }
                    if ($Test) {
                        Invoke-BloodTest -Db $db -ExtraArgs @('.') -Label 'projector test'
                    }
                    Invoke-Native -Exe $bloodExe -Arguments @(
                        '--db', $db, 'build', '--release', '--opt', $opt, '--lto', $lto,
                        'projector.main', '-o', $built
                    ) -Label 'isocast-projector.exe build'
                } finally {
                    Pop-Location
                }
                Install-Artifact -Src $built -DstDir $dst
                $ran.Add('projector')
            }
            { $_ -in 'isocast-browser', 'isocast-vst3' } {
                Write-Host "==> [$track]"
                $script = Join-Path $BloodDir $helpers[$track]
                $dir = Split-Path -Parent $script
                if (-not (Test-Path -LiteralPath $script -PathType Leaf)) {
                    Note-Skip $track 'No Windows backend in this checkout'
                    continue
                }
                $db = Join-Path $dbRoot $track
                $stage = if ($OutDir) { Join-Path $scratch $track } else { Join-Path $dir 'out' }
                & $script -Blood $bloodExe -OutDir $stage -DbDir $db -Check:$Check -Test:$Test
                if ($OutDir) { Install-Artifact -Src (Join-Path $stage "$track.exe") -DstDir $OutDir }
                $ran.Add($track)
            }
            'isocast-browser-linux' { Note-Skip 'isocast-browser-linux' 'Linux-only (Windows uses isocast-browser)'; continue }
            'isocast-media' { Note-Skip 'isocast-media' 'Linux-only'; continue }
            'isocast-vst2' { Note-Skip 'isocast-vst2' 'Linux-only'; continue }
            'log-relay' { Note-Skip 'log-relay' 'Unix-only (POSIX signal/fcntl/poll; Rust hook is cfg(unix))'; continue }
            'deck' { Note-Skip 'deck' 'Unix-only (getppid/Unix socket; process plugins unsupported on Windows)'; continue }

            'isocast-run' {
                Write-Host '==> [isocast-run]'
                $dir = Join-Path $BloodDir 'apps\isocast-run'
                $db = Join-Path $dbRoot 'isocast-run'
                $stage = if ($OutDir) { Join-Path $scratch 'isocast-run' } else { Join-Path $dir 'out' }
                & (Join-Path $dir 'build.ps1') -Blood $bloodExe -OutDir $stage -BloodSrc $BloodSrc -DbDir $db -Check:$Check -Test:$Test
                if ($OutDir) {
                    Install-Artifact -Src (Join-Path $stage 'isocast-run.exe') -DstDir $OutDir
                }
                $ran.Add('isocast-run')
            }

            'pkg' {
                Write-Host '==> [pkg]'
                $pkgStage = Join-Path $scratch 'pkg-ws'
                if (Test-Path -LiteralPath $pkgStage) {
                    Remove-Item -LiteralPath $pkgStage -Recurse -Force
                }
                Copy-Item -LiteralPath (Join-Path $BloodDir 'pkg') -Destination $pkgStage -Recurse -Force
                # Drop Unix- and macOS-only leaf packages before loading the workspace.
                foreach ($rel in @(
                    'mediaio\posix', 'ipc\unix', 'reactor\posix',
                    'frame\iosurface', 'compositor\metal', 'audiograph\coreaudio',
                    'codec\vt', 'codec\audiotoolbox', 'capture\sck', 'capture\avf',
                    'display\calayer', 'typeset\coretext', 'secrets\keychain',
                    'frame\dmabuf', 'codec\nvenc\package.blood', 'codec\nvenc\live.blood', 'codec\nvenc\native', 'codec\vaapi',
                    'compositor\vulkan', 'audiograph\pipewire', 'capture\v4l2',
                    'capture\pipewire', 'display\wayland', 'secrets\secretservice', 'typeset\pango'
                )) {
                    $drop = Join-Path $pkgStage $rel
                    if (Test-Path -LiteralPath $drop) {
                        Remove-Item -LiteralPath $drop -Recurse -Force
                    }
                }
                $db = Join-Path $dbRoot 'pkg'
                $prevCso = $env:BLOOD_COMPOSITOR_CSO
                $prevRepo = $env:BLOOD_PKG_OFFICIAL_REPO
                $prevLocal = $env:BLOOD_PKG_ALLOW_LOCAL
                $shaderScript = Join-Path $pkgStage 'compositor\d3d11\build-shaders.ps1'
                Push-Location -LiteralPath $pkgStage
                try {
                    if ($BloodSrc -and (Test-Path -LiteralPath (Join-Path $BloodSrc '.git') -PathType Container)) {
                        $env:BLOOD_PKG_OFFICIAL_REPO = $BloodSrc
                        $env:BLOOD_PKG_ALLOW_LOCAL = '1'
                    }
                    if (Test-Path -LiteralPath 'package.lock') {
                        Invoke-Native -Exe $bloodExe -Arguments @('pkg', 'fetch') -Label 'pkg fetch'
                    }
                    if (Test-Path -LiteralPath $shaderScript) {
                        $csoDir = Join-Path $scratch 'd3d11-cso'
                        & $shaderScript -OutDir $csoDir
                        $env:BLOOD_COMPOSITOR_CSO = $csoDir
                    }
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'load', '.') -Label 'pkg load'
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'check', '.') -Label 'pkg check'
                    if ($Check) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', '.') -Label 'pkg lint'
                    }
                    if ($Test) {
                        Invoke-BloodTest -Db $db -ExtraArgs @('.') -Label 'pkg test'
                    }
                } finally {
                    $env:BLOOD_PKG_OFFICIAL_REPO = $prevRepo
                    $env:BLOOD_PKG_ALLOW_LOCAL = $prevLocal
                    if ($null -eq $prevCso) {
                        Remove-Item -LiteralPath 'Env:BLOOD_COMPOSITOR_CSO' -ErrorAction SilentlyContinue
                    } else {
                        $env:BLOOD_COMPOSITOR_CSO = $prevCso
                    }
                    Pop-Location
                }
                $ran.Add('pkg')
            }

            'isocastd' {
                Write-Host '==> [isocastd]'
                $dir = Join-Path $BloodDir 'apps\isocastd-win'
                $stage = if ($OutDir) { Join-Path $scratch 'isocastd' } else { Join-Path $dir 'out' }
                $prevRepo = $env:BLOOD_PKG_OFFICIAL_REPO
                $prevLocal = $env:BLOOD_PKG_ALLOW_LOCAL
                try {
                    if ($BloodSrc -and (Test-Path -LiteralPath (Join-Path $BloodSrc '.git') -PathType Container)) {
                        $env:BLOOD_PKG_OFFICIAL_REPO = $BloodSrc
                        $env:BLOOD_PKG_ALLOW_LOCAL = '1'
                    }
                    $daemonArgs = @{ Blood = $bloodExe; OutDir = $stage; Check = $Check; Test = $Test }
                    if ($CacheDir) { $daemonArgs['CacheDir'] = $CacheDir }
                    & (Join-Path $dir 'build.ps1') @daemonArgs
                } finally {
                    $env:BLOOD_PKG_OFFICIAL_REPO = $prevRepo
                    $env:BLOOD_PKG_ALLOW_LOCAL = $prevLocal
                }
                if ($OutDir) {
                    Install-Artifact -Src (Join-Path $stage 'isocastd-blood.exe') -DstDir $OutDir
                }
                if ($env:ISOCAST_RELEASE_PAYLOAD -eq 'blood') {
                    $identity = & (Join-Path $stage 'isocastd-blood.exe') --build-identity | ConvertFrom-Json
                    if ($LASTEXITCODE -ne 0 -or $identity.commit -cne $env:ISOCAST_BUILD_COMMIT -or $identity.provenance -cne 'release') {
                        throw 'Incorrect Windows release build identity'
                    }
                }
                $ran.Add('isocastd')
            }

            'isocast-ui' {
                Write-Host '==> [isocast-ui]'
                $dir = Join-Path $BloodDir 'apps\isocast-ui'
                $stage = if ($OutDir) { Join-Path $scratch 'isocast-ui' } else { Join-Path $dir 'out' }
                $prevRepo = $env:BLOOD_PKG_OFFICIAL_REPO
                $prevLocal = $env:BLOOD_PKG_ALLOW_LOCAL
                try {
                    if ($BloodSrc -and (Test-Path -LiteralPath (Join-Path $BloodSrc '.git') -PathType Container)) {
                        $env:BLOOD_PKG_OFFICIAL_REPO = $BloodSrc
                        $env:BLOOD_PKG_ALLOW_LOCAL = '1'
                    }
                    & (Join-Path $dir 'build.ps1') -Blood $bloodExe -OutDir $stage -Check:$Check -Test:$Test
                } finally {
                    $env:BLOOD_PKG_OFFICIAL_REPO = $prevRepo
                    $env:BLOOD_PKG_ALLOW_LOCAL = $prevLocal
                }
                if ($OutDir) {
                    Install-Artifact -Src (Join-Path $stage 'isocast-ui-blood.exe') -DstDir $OutDir
                    Copy-Item -LiteralPath (Join-Path $stage 'fonts') -Destination $OutDir -Recurse -Force
                }
                $ran.Add('isocast-ui')
            }

            'sdk' {
                Write-Host '==> [sdk]'
                $dir = Join-Path $BloodDir 'sdk'
                $db = Join-Path $dbRoot 'sdk'
                Push-Location -LiteralPath $dir
                try {
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'load', '.') -Label 'sdk load'
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'check', '.') -Label 'sdk check'
                    if ($Check) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', '.') -Label 'sdk lint'
                    }
                    if ($Test) {
                        Invoke-BloodTest -Db $db -ExtraArgs @('.') -Label 'sdk test'
                    }
                } finally {
                    Pop-Location
                }
                $ran.Add('sdk')
            }

            'flac' {
                Write-Host '==> [flac]'
                $dir = Join-Path $BloodDir 'flac'
                $db = Join-Path $dbRoot 'flac'
                $pkgDir = Join-Path $dir 'pkg'
                $sums = Join-Path $dir 'pkg.sha256'
                $needFetch = (-not (Test-Path -LiteralPath (Join-Path $pkgDir 'flac') -PathType Container)) -or
                             (-not (Test-Path -LiteralPath (Join-Path $pkgDir 'audio') -PathType Container))
                if ($needFetch) {
                    Ensure-StagedPkg -DestDir $pkgDir -SumsPath $sums -PkgSubdir 'pkg' -FromSrc $BloodSrc -Label 'pkg/{flac,audio}'
                } elseif ($Check) {
                    $entries = @(Read-ChecksumManifest -SumsPath $sums)
                    if (-not (Test-ChecksumDir -Dir $pkgDir -Entries $entries)) {
                        throw 'flac/pkg checksum verification failed'
                    }
                    Write-Host '  pkg/ checksums ok'
                }
                $opt = if ($env:BLOOD_OPT) { $env:BLOOD_OPT } else { '3' }
                $lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'full' }
                $libLto = if ($env:BLOOD_LIB_LTO) { $env:BLOOD_LIB_LTO } else { 'off' }
                $stage = if ($OutDir) { Join-Path $scratch 'flac' } else { Join-Path $dir 'out' }
                New-Item -ItemType Directory -Force -Path $stage | Out-Null
                Push-Location -LiteralPath $dir
                try {
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'load', '.') -Label 'flac load'
                    if ($Check) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'check', 'isoflac', 'cli', 'audio_qa') -Label 'flac check'
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', 'isoflac', 'cli', 'audio_qa') -Label 'flac lint'
                    }
                    if ($Test) {
                        Invoke-BloodTest -Db $db -ExtraArgs @('--release', 'isoflac', 'cli', 'audio_qa') -Label 'flac test'
                    }
                    # Blood v0.0.28 has no Windows staticlib writer; emit a C-ABI DLL (+ import .lib).
                    $genHdr = Join-Path $stage 'isoflac.generated.h'
                    $dllOut = Join-Path $stage 'isoflac.dll'
                    Invoke-Native -Exe $bloodExe -Arguments @(
                        '--db', $db, 'build', '--release', '--opt', $opt, '--lto', $libLto,
                        '--emit', 'cdylib', '--rt-prefix', 'isoflac', '--emit-header', $genHdr,
                        'isoflac', '-o', $dllOut
                    ) -Label 'isoflac.dll build'
                    Copy-Item -LiteralPath (Join-Path $dir 'isoflac.h') -Destination (Join-Path $stage 'isoflac.h') -Force
                    $flacExe = Join-Path $stage 'isocast-flac.exe'
                    Invoke-Native -Exe $bloodExe -Arguments @(
                        '--db', $db, 'build', '--release', '--opt', $opt, '--lto', $lto,
                        'isocast_flac.main', '-o', $flacExe
                    ) -Label 'isocast-flac.exe build'
                    $qaExe = Join-Path $stage 'isocast-audio-qa.exe'
                    Invoke-Native -Exe $bloodExe -Arguments @(
                        '--db', $db, 'build', '--release', '--opt', $opt, '--lto', $lto,
                        'isocast_audio_qa.main', '-o', $qaExe
                    ) -Label 'isocast-audio-qa.exe build'
                    $hdrTu = Join-Path $scratch 'isoflac_hdr_check.c'
                    [IO.File]::WriteAllText($hdrTu, "#include `"isoflac.generated.h`"`n#include `"isoflac.h`"`n")
                    Invoke-Native -Exe $clangExe -Arguments @(
                        '-std=c11', '-Wall', '-Wextra', '-Werror', '-Wpedantic', '-fsyntax-only',
                        "-I$stage", $hdrTu
                    ) -Label 'isoflac.h C11 check'
                    Write-Host '  header check: isoflac.h matches isoflac.generated.h (C11 -Werror)'
                } finally {
                    Pop-Location
                }
                if ($OutDir) {
                    Install-Artifact -Src (Join-Path $stage 'isoflac.dll') -DstDir $OutDir
                    $impLib = Join-Path $stage 'isoflac.lib'
                    if (Test-Path -LiteralPath $impLib -PathType Leaf) {
                        Install-Artifact -Src $impLib -DstDir $OutDir
                    }
                    Install-Artifact -Src (Join-Path $stage 'isoflac.h') -DstDir $OutDir
                    Install-Artifact -Src (Join-Path $stage 'isocast-flac.exe') -DstDir $OutDir
                    Install-Artifact -Src (Join-Path $stage 'isocast-audio-qa.exe') -DstDir $OutDir
                }
                $ran.Add('flac')
            }

            'ctl' {
                Write-Host '==> [ctl]'
                $dir = Join-Path $BloodDir 'ctl'
                $db = Join-Path $dbRoot 'ctl'
                $opt = if ($env:BLOOD_OPT) { $env:BLOOD_OPT } else { 'z' }
                $lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'full' }
                $dst = if ($OutDir) { $OutDir } else { Join-Path $dir 'out' }
                $built = Join-Path (Join-Path $scratch 'ctl') 'isocast-ctl.exe'
                New-Item -ItemType Directory -Force -Path (Split-Path -Parent $built) | Out-Null
                $ws = Join-Path $scratch 'ctl-ws'
                $app = Join-Path $ws 'ctl'
                New-Item -ItemType Directory -Force -Path $app, "$ws\pkg\isocast", "$ws\pkg\secrets" | Out-Null
                Copy-Item -LiteralPath "$BloodDir\pkg\tlsx" -Destination "$ws\pkg\tlsx" -Recurse
                Copy-Item -LiteralPath "$BloodDir\pkg\isocast\remote" -Destination "$ws\pkg\isocast\remote" -Recurse
                Copy-Item -LiteralPath "$BloodDir\pkg\isocast\handoff" -Destination "$ws\pkg\isocast\handoff" -Recurse
                Copy-Item -LiteralPath "$BloodDir\remote-client" -Destination "$ws\remote-client" -Recurse
                Copy-Item -Path "$BloodDir\pkg\secrets\*.blood" -Destination "$ws\pkg\secrets"
                Copy-Item -LiteralPath "$BloodDir\pkg\secrets\wincred" -Destination "$ws\pkg\secrets\wincred" -Recurse
                Copy-Item -Path "$dir\*.blood" -Destination $app
                Copy-Item -LiteralPath "$dir\native" -Destination "$app\native" -Recurse
                Copy-Item -LiteralPath "$dir\package.lock" -Destination $ws
                $manifest = [IO.File]::ReadAllText("$dir\package.blood").Replace('secrets.keychain', 'secrets.wincred')
                [IO.File]::WriteAllText("$app\package.blood", $manifest)
                [IO.File]::WriteAllText("$ws\workspace.blood", 'Workspace { toolchain: "0.0.28", members: ["pkg/**", "remote-client", "ctl"] }' + "`n")
                $commit = if ($env:ISOCAST_BUILD_COMMIT) { $env:ISOCAST_BUILD_COMMIT } else { 'unknown' }
                if ($commit -cnotmatch '\A[A-Za-z0-9._+-]{1,64}\z' -or
                    ($commit -eq 'unknown' -and ($env:ISOCAST_RELEASE_BUILD -or $env:ISOCAST_WINDOWS_BUILD_VERSION -or $env:ISOCAST_BUILD_VERSION))) {
                    throw 'Invalid or missing ISOCAST_BUILD_COMMIT for Hello'
                }
                $version = & "$BloodDir\product-version.ps1"
                $stamp = "namespace isocast_ctl`npriv const CTL_VERSION: str = `"$version`"`npriv const BUILD_COMMIT: str = `"$commit`"`n" +
                         "priv bundle Credentials = { secrets.wincred.Sys, secrets.wincred.Live }`n"
                [IO.File]::WriteAllText("$app\build.blood", $stamp, [Text.Encoding]::ASCII)
                $prevRepo = $env:BLOOD_PKG_OFFICIAL_REPO
                $prevLocal = $env:BLOOD_PKG_ALLOW_LOCAL
                Push-Location -LiteralPath $ws
                try {
                    if ($BloodSrc -and (Test-Path -LiteralPath (Join-Path $BloodSrc '.git') -PathType Container)) {
                        $env:BLOOD_PKG_OFFICIAL_REPO = $BloodSrc
                        $env:BLOOD_PKG_ALLOW_LOCAL = '1'
                    }
                    Invoke-Native -Exe $bloodExe -Arguments @('pkg', 'fetch') -Label 'ctl pkg fetch'
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'load', '.') -Label 'ctl load'
                    if ($Check) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'check', 'isocast.remote_client', 'isocast_ctl') -Label 'ctl check'
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', 'isocast.remote_client') -Label 'remote_client lint'
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', '--dead', '--entry', 'isocast_ctl.main') -Label 'ctl lint'
                    }
                    if ($Test) {
                        Invoke-BloodTest -Db $db -ExtraArgs @('isocast.remote_client', 'isocast_ctl') -Label 'ctl test'
                    }
                    Invoke-Native -Exe $bloodExe -Arguments @(
                        '--db', $db, 'build', '--release', '--opt', $opt, '--lto', $lto,
                        'isocast_ctl.main', '-o', $built
                    ) -Label 'isocast-ctl.exe build'
                } finally {
                    $env:BLOOD_PKG_OFFICIAL_REPO = $prevRepo
                    $env:BLOOD_PKG_ALLOW_LOCAL = $prevLocal
                    Pop-Location
                }
                Install-Artifact -Src $built -DstDir $dst
                $ran.Add('ctl')
            }

            'mcp' {
                Write-Host '==> [mcp]'
                $dir = Join-Path $BloodDir 'mcp'
                $db = Join-Path $dbRoot 'mcp'
                if ($Check) {
                    $pyExe = Resolve-PythonExe -Requested $Python
                    Write-Host '  checking gen_index.blood'
                    Invoke-Native -Exe $pyExe -Arguments @((Join-Path $dir 'gen_openrpc.py'), '--check') -Label 'gen_openrpc.py --check'
                }
                $opt = if ($env:BLOOD_OPT) { $env:BLOOD_OPT } else { 'z' }
                $lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'full' }
                $dst = if ($OutDir) { $OutDir } else { Join-Path $dir 'out' }
                $built = Join-Path (Join-Path $scratch 'mcp') 'isocast-mcp.exe'
                New-Item -ItemType Directory -Force -Path (Split-Path -Parent $built) | Out-Null
                $ws = Join-Path $scratch 'mcp-ws'
                $app = Join-Path $ws 'mcp'
                New-Item -ItemType Directory -Force -Path $app, "$ws\pkg\isocast", "$ws\pkg\secrets" | Out-Null
                Copy-Item -LiteralPath "$BloodDir\pkg\tlsx" -Destination "$ws\pkg\tlsx" -Recurse
                Copy-Item -LiteralPath "$BloodDir\pkg\isocast\remote" -Destination "$ws\pkg\isocast\remote" -Recurse
                Copy-Item -LiteralPath "$BloodDir\pkg\isocast\handoff" -Destination "$ws\pkg\isocast\handoff" -Recurse
                Copy-Item -LiteralPath "$BloodDir\remote-client" -Destination "$ws\remote-client" -Recurse
                Copy-Item -Path "$BloodDir\pkg\secrets\*.blood" -Destination "$ws\pkg\secrets"
                Copy-Item -LiteralPath "$BloodDir\pkg\secrets\wincred" -Destination "$ws\pkg\secrets\wincred" -Recurse
                Copy-Item -Path "$dir\*.blood" -Destination $app
                Copy-Item -LiteralPath "$dir\native" -Destination "$app\native" -Recurse
                Copy-Item -LiteralPath "$dir\package.lock" -Destination $ws
                $manifest = [IO.File]::ReadAllText("$dir\package.blood").Replace('secrets.keychain', 'secrets.wincred')
                [IO.File]::WriteAllText("$app\package.blood", $manifest)
                [IO.File]::WriteAllText("$ws\workspace.blood", 'Workspace { toolchain: "0.0.28", members: ["pkg/**", "remote-client", "mcp"] }' + "`n")
                $commit = if ($env:ISOCAST_BUILD_COMMIT) { $env:ISOCAST_BUILD_COMMIT } else { 'unknown' }
                if ($commit -cnotmatch '\A[A-Za-z0-9._+-]{1,64}\z' -or
                    ($commit -eq 'unknown' -and ($env:ISOCAST_RELEASE_BUILD -or $env:ISOCAST_WINDOWS_BUILD_VERSION -or $env:ISOCAST_BUILD_VERSION))) {
                    throw 'Invalid or missing ISOCAST_BUILD_COMMIT for Hello'
                }
                $stamp = "namespace isocast_mcp`npriv const BUILD_COMMIT: str = `"$commit`"`n" +
                         "priv bundle Credentials = { secrets.wincred.Sys, secrets.wincred.Live }`n"
                [IO.File]::WriteAllText("$app\build.blood", $stamp, [Text.Encoding]::ASCII)
                $prevRepo = $env:BLOOD_PKG_OFFICIAL_REPO
                $prevLocal = $env:BLOOD_PKG_ALLOW_LOCAL
                Push-Location -LiteralPath $ws
                try {
                    if ($BloodSrc -and (Test-Path -LiteralPath (Join-Path $BloodSrc '.git') -PathType Container)) {
                        $env:BLOOD_PKG_OFFICIAL_REPO = $BloodSrc
                        $env:BLOOD_PKG_ALLOW_LOCAL = '1'
                    }
                    Invoke-Native -Exe $bloodExe -Arguments @('pkg', 'fetch') -Label 'mcp pkg fetch'
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'load', '.') -Label 'mcp load'
                    if ($Check) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'check', 'isocast.remote_client', 'isocast_mcp') -Label 'mcp check'
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', 'isocast.remote_client') -Label 'remote_client lint'
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', '--dead', '--entry', 'isocast_mcp.main') -Label 'mcp lint'
                    }
                    if ($Test) {
                        Invoke-BloodTest -Db $db -ExtraArgs @('isocast.remote_client', 'isocast_mcp') -Label 'mcp test'
                    }
                    Invoke-Native -Exe $bloodExe -Arguments @(
                        '--db', $db, 'build', '--release', '--opt', $opt, '--lto', $lto,
                        'isocast_mcp.main', '-o', $built
                    ) -Label 'isocast-mcp.exe build'
                } finally {
                    $env:BLOOD_PKG_OFFICIAL_REPO = $prevRepo
                    $env:BLOOD_PKG_ALLOW_LOCAL = $prevLocal
                    Pop-Location
                }
                Install-Artifact -Src $built -DstDir $dst
                $ran.Add('mcp')
            }

            'gain-wasm' {
                Write-Host '==> [gain-wasm]'
                $dir = Join-Path (Join-Path $BloodDir 'plugins') 'gain-wasm'
                $db = Join-Path $dbRoot 'gain-wasm'
                $wasmLd = Resolve-WasmLd -ClangExe $clangExe
                if (-not $wasmLd) {
                    throw 'wasm-ld.exe not found; install LLVM with LLD or set BLOOD_WASM_LD'
                }
                $env:BLOOD_WASM_LD = $wasmLd
                $stage = if ($OutDir) { Join-Path $scratch 'gain-wasm' } else { Join-Path $dir 'out' }
                New-Item -ItemType Directory -Force -Path $stage | Out-Null
                $rawWasm = Join-Path $stage 'gain-blood.raw.wasm'
                $outWasm = Join-Path $stage 'gain-blood.wasm'
                Push-Location -LiteralPath $dir
                try {
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'load', '.') -Label 'gain-wasm load'
                    if ($Check) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'check', '.') -Label 'gain-wasm check'
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', '.') -Label 'gain-wasm lint'
                    }
                    if ($Test) {
                        Invoke-BloodTest -Db $db -ExtraArgs @('.') -Label 'gain-wasm test'
                    }
                    Invoke-Native -Exe $bloodExe -Arguments @(
                        '--db', $db, 'build', '--release', '--opt', 'z',
                        '--target', 'wasm32-unknown-unknown', '--emit', 'cdylib',
                        'gain_wasm', '-o', $rawWasm
                    ) -Label 'gain-blood.wasm build'
                } finally {
                    Pop-Location
                }
                $wasmOpt = Get-Command 'wasm-opt.exe' -CommandType Application -ErrorAction SilentlyContinue
                if ($wasmOpt) {
                    Invoke-Native -Exe (@($wasmOpt)[0].Source) -Arguments @(
                        '-Oz', '--converge', '--enable-simd', '--enable-bulk-memory',
                        '--enable-mutable-globals', '--enable-sign-ext',
                        '--enable-nontrapping-float-to-int', '--strip-debug', '--strip-producers',
                        $rawWasm, '-o', $outWasm
                    ) -Label 'wasm-opt'
                } else {
                    Copy-Item -LiteralPath $rawWasm -Destination $outWasm -Force
                }
                if ($OutDir) {
                    Install-Artifact -Src $outWasm -DstDir $OutDir
                }
                $ran.Add('gain-wasm')
            }

            'take-qa' {
                Write-Host '==> [take-qa]'
                $dir = Join-Path $BloodDir 'take-qa'
                $db = Join-Path $dbRoot 'take-qa'
                $opt = if ($env:BLOOD_OPT) { $env:BLOOD_OPT } else { 'z' }
                $lto = if ($env:BLOOD_LTO) { $env:BLOOD_LTO } else { 'full' }
                $dst = if ($OutDir) { $OutDir } else { Join-Path $dir 'out' }
                $built = Join-Path (Join-Path $scratch 'take-qa') 'isocast-take-qa.exe'
                New-Item -ItemType Directory -Force -Path (Split-Path -Parent $built) | Out-Null
                Push-Location -LiteralPath $dir
                try {
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'load', '.') -Label 'take-qa load'
                    if ($Check) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'check', '.') -Label 'take-qa check'
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', '--dead', '--entry', 'isocast_take_qa.main') -Label 'take-qa lint'
                    }
                    if ($Test) {
                        Invoke-BloodTest -Db $db -ExtraArgs @('.') -Label 'take-qa test'
                    }
                    Invoke-Native -Exe $bloodExe -Arguments @(
                        '--db', $db, 'build', '--release', '--opt', $opt, '--lto', $lto,
                        'isocast_take_qa.main', '-o', $built
                    ) -Label 'isocast-take-qa.exe build'
                } finally {
                    Pop-Location
                }
                Install-Artifact -Src $built -DstDir $dst
                $ran.Add('take-qa')
            }

            'verify' {
                $dir = Join-Path $BloodDir 'verify'
                $pkgDir = Join-Path (Join-Path $dir 'pkg') 'verify'
                $sums = Join-Path $dir 'pkg-verify.sha256'
                if (-not (Test-Path -LiteralPath $pkgDir -PathType Container)) {
                    if (-not $WithVerify) {
                        Note-Skip 'verify' 'pkg/verify not staged; pass -WithVerify'
                        continue
                    }
                    Write-Host '==> [verify] staging pkg/verify'
                    Ensure-StagedPkg -DestDir $pkgDir -SumsPath $sums -PkgSubdir 'pkg/verify' -FromSrc $BloodSrc -Label 'pkg/verify'
                } elseif ($Check) {
                    $entries = @(Read-ChecksumManifest -SumsPath $sums)
                    if (-not (Test-ChecksumDir -Dir $pkgDir -Entries $entries)) {
                        throw 'verify/pkg/verify checksum verification failed'
                    }
                    Write-Host '==> [verify] pkg/verify checksums ok'
                }
                Write-Host '==> [verify]'
                $db = Join-Path $dbRoot 'verify'
                Push-Location -LiteralPath $dir
                try {
                    Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'load', '.') -Label 'verify load'
                    if ($Check -or -not $Test) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, '--all-errors', 'check', 'models') -Label 'verify check'
                    }
                    if ($Check) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'lint', 'models') -Label 'verify lint'
                    }
                    if ($Test) {
                        Invoke-Native -Exe $bloodExe -Arguments @('--db', $db, 'test', '--engine', 'native', '--release', 'models') -Label 'verify test'
                    }
                } finally {
                    Pop-Location
                }
                $ran.Add('verify')
            }
        }
    }

    Write-Host '==> summary'
    $ranText = if ($ran.Count -gt 0) { $ran -join ' ' } else { 'none' }
    Write-Host "  ran: $ranText"
    if ($skipped.Count -gt 0) {
        Write-Host "  skipped: $($skipped -join ', ')"
    }
    if ($OutDir -and $installed.Count -gt 0) {
        Write-Host "  installed in ${OutDir}:"
        foreach ($name in $installed) {
            $len = (Get-Item -LiteralPath (Join-Path $OutDir $name)).Length
            Write-Host ('    {0,-24} {1,10} bytes' -f $name, $len)
        }
    }
} finally {
    $env:BLOOD_CC = $prevCc
    $env:BLOOD_CPU = $prevCpu
    $env:BLOOD_CACHE_DIR = $prevCache
    $env:PATH = $prevPath
    $env:BLOOD_WASM_LD = $prevWasmLd
    $env:BLOOD_RT_SCRUB = $prevScrub
    $env:BLOOD_RT_NOCACHE = $prevNoCache
    if (Test-Path -LiteralPath $scratch) {
        Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
    }
}
