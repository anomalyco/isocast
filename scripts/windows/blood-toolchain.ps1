# Verify before extraction; keep bin and the sealed std-store together.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$version = (Get-Content -Raw -LiteralPath 'blood\.blood-version').Trim()
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'Invalid .blood-version' }
$archive = "blood-$version-windows-x86_64.zip"
$pattern = '^[a-f0-9]{64}  ' + [regex]::Escape($archive) + '$'
$entries = @(Get-Content -LiteralPath 'blood\toolchain.sha256' | Where-Object { $_ -cmatch $pattern })
if ($entries.Count -ne 1) { throw "Expected one SHA-256 for $archive" }
$zip = Join-Path $env:RUNNER_TEMP $archive
$dest = Join-Path $env:RUNNER_TEMP 'blood'
$url = "https://github.com/anomalyco/blood/releases/download/v$version/$archive"
Invoke-WebRequest -Uri $url -OutFile $zip -TimeoutSec 300 -UseBasicParsing
if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $entries[0].Substring(0, 64)) {
  throw "SHA-256 mismatch for $archive"
}
New-Item -ItemType Directory -Path $dest | Out-Null
tar.exe -xf $zip -C $dest
if ($LASTEXITCODE -ne 0) { throw "Could not extract $archive" }
$exe = Join-Path $dest 'bin\blood.exe'
$sysroot = Join-Path $dest 'share\blood\std-store\sysroot.k2'
foreach ($path in @($exe, $sysroot)) {
  if ((Get-Item -LiteralPath $path).Length -le 0) { throw "Empty file: $path" }
}
return $exe
