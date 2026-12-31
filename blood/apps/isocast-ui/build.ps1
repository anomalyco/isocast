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
            'isocast\proto','isocast\remote','isocast\templates','layout','mediatime','platform','secrets','slides','srt')) {
        $dir = Join-Path $work "pkg\$rel"
        $null = New-Item -ItemType Directory -Path $dir -Force
        Copy-Item "$root\pkg\$rel\*.blood" $dir
    }
    Copy-Item "$PSScriptRoot\*.blood" $app
    Copy-Item "$PSScriptRoot\native\*_win.c" "$app\native"
    Copy-Item "$PSScriptRoot\package.lock" $work
    [IO.File]::WriteAllText("$work\workspace.blood", 'Workspace { toolchain: "0.0.28", members: ["pkg/**", "apps/*"] }' + "`n")
    Push-Location $work
    try {
        Run-Blood pkg fetch
        Run-Blood --all-errors load .
        if ($Check) {
            Run-Blood --all-errors check isocast-ui
            Run-Blood lint isocast-ui
        }
        $bin = Join-Path $OutDir 'isocast-ui-blood.exe'
        Run-Blood build --release --opt z --lto full isocast_ui.main -o $bin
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
