[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'shaders'),
    [string]$Fxc = ''
)

$ErrorActionPreference = 'Stop'
if (!$Fxc) {
    $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    $compiler = Get-ChildItem "$kits\*\x64\fxc.exe" -File |
        Where-Object { $_.Directory.Parent.Name -match '^\d+\.\d+\.\d+\.\d+$' } |
        Sort-Object { [version]$_.Directory.Parent.Name } -Descending |
        Select-Object -First 1
    if (!$compiler) { throw 'Install the Windows SDK x64 tools or pass -Fxc <path>.' }
    $Fxc = $compiler.FullName
}

$source = Join-Path $PSScriptRoot 'shaders\compositor.hlsl'
$null = New-Item -ItemType Directory -Force -Path $OutDir
foreach ($entry in 'vs_layer', 'vs_full', 'ps_layer', 'ps_scale', 'ps_y', 'ps_uv', 'ps_rgb') {
    $profile = $entry.Substring(0, 2) + '_5_0'
    $output = Join-Path $OutDir "$entry.cso"
    & $Fxc /nologo /WX /Ges /O3 /Qstrip_debug /Qstrip_reflect /T $profile /E $entry /Fo $output $source
    if ($LASTEXITCODE -ne 0) { throw "fxc failed for $entry ($LASTEXITCODE)" }
}
