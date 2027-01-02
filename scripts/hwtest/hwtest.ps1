# Windows PowerShell 5.1. Pass flags with & ([scriptblock]::Create((irm ...))) --keep ...
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $base = '@BASE@'
    $archive = '@windows-x64@'
    $expected = '@windows-x64-sha@'
    if (-not [Environment]::Is64BitOperatingSystem -or
        ($env:PROCESSOR_ARCHITEW6432 -and $env:PROCESSOR_ARCHITEW6432 -ne 'AMD64') -or
        (!$env:PROCESSOR_ARCHITEW6432 -and $env:PROCESSOR_ARCHITECTURE -ne 'AMD64')) {
        throw 'Windows x64 required.'
    }
    $kit = Join-Path ([IO.Path]::GetTempPath()) ('ihw-' + [Guid]::NewGuid().ToString('N').Substring(0,16))
    $null = New-Item -ItemType Directory -Path $kit
    $preserve = $false
    try {
        [Console]::Error.WriteLine('Downloading Isocast edge (@COMMIT@)...')
        $zip = Join-Path $kit 'kit.zip'
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$archive" -OutFile $zip -TimeoutSec 120
        if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $expected) {
            throw 'Isocast archive checksum mismatch.'
        }
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [IO.Compression.ZipFile]::ExtractToDirectory($zip, $kit)
        Remove-Item -LiteralPath $zip
        $preserve = $args -ccontains '--keep'
        & (Join-Path $kit 'hwprobe.exe') $kit @args
        $code = $LASTEXITCODE
        if ($code -ne 0) { throw "Isocast hardware test exited $code." }
    } finally {
        if ($preserve) {
            Get-ChildItem -LiteralPath $kit -Filter 'run-*' -Directory -Force |
                ForEach-Object { Remove-Item -LiteralPath $_.FullName -Recurse -Force }
        } else {
            Remove-Item -LiteralPath $kit -Recurse -Force
        }
    }
} @args
