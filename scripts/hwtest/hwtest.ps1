# Windows PowerShell 5.1 or pwsh 7. Pass flags with & ([scriptblock]::Create((irm ...))) --keep ...
& {
    $ErrorActionPreference = 'Stop'
    $PSNativeCommandUseErrorActionPreference = $false
    $base = '@BASE@'
    $archive = '@windows-x64@'
    $expected = '@windows-x64-sha@'
    if (-not [Environment]::Is64BitOperatingSystem -or
        ($env:PROCESSOR_ARCHITEW6432 -and $env:PROCESSOR_ARCHITEW6432 -ne 'AMD64') -or
        (!$env:PROCESSOR_ARCHITEW6432 -and $env:PROCESSOR_ARCHITECTURE -ne 'AMD64')) {
        throw 'Windows x64 required.'
    }
    Add-Type -AssemblyName System.Net.Http
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    function Get-Kit($url, $dest) {
        $client = [Net.Http.HttpClient]::new()
        $client.Timeout = [TimeSpan]::FromSeconds(45)
        $clock = [Diagnostics.Stopwatch]::StartNew()
        try {
            for ($attempt = 1; ; $attempt++) {
                $reply = $file = $null
                try {
                    $reply = $client.GetAsync($url, [Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
                    $null = $reply.EnsureSuccessStatusCode()
                    $stream = $reply.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
                    $file = [IO.File]::Create($dest)
                    $buffer = [byte[]]::new(65536)
                    while ($true) {
                        $left = 900000 - $clock.ElapsedMilliseconds
                        $read = $stream.ReadAsync($buffer, 0, $buffer.Length)
                        if ($left -le 0 -or !$read.Wait([int][Math]::Min(45000L, $left))) { throw 'Download stalled or timed out.' }
                        if (!$read.Result) { return }
                        $file.Write($buffer, 0, $read.Result)
                    }
                } catch {
                    if ($attempt -ge 4 -or $clock.Elapsed.TotalSeconds -ge 900) { throw }
                } finally {
                    if ($file) { $file.Dispose() }
                    if ($reply) { $reply.Dispose() }
                }
            }
        } finally { $client.Dispose() }
    }
    $kit = [IO.Path]::Combine([IO.Path]::GetTempPath(), 'ihw-' + [Guid]::NewGuid().ToString('N').Substring(0,16))
    $null = [IO.Directory]::CreateDirectory($kit)
    $preserve = $false
    try {
        [Console]::Error.WriteLine('Downloading Isocast edge (@COMMIT@)...')
        $zip = [IO.Path]::Combine($kit, 'kit.zip')
        Get-Kit "$base/$archive" $zip
        $hash = [Security.Cryptography.SHA256]::Create()
        $inputFile = [IO.File]::OpenRead($zip)
        try { $actual = [BitConverter]::ToString($hash.ComputeHash($inputFile)).Replace('-', '') }
        finally { $inputFile.Dispose(); $hash.Dispose() }
        if ($actual -ne $expected) { throw 'Isocast archive checksum mismatch.' }
        [IO.Compression.ZipFile]::ExtractToDirectory($zip, $kit)
        [IO.File]::Delete($zip)
        & ([IO.Path]::Combine($kit, 'hwprobe.exe')) $kit @args
        $code = $LASTEXITCODE
        $preserve = ($args -ccontains '--keep') -and ($code -in 0,1)
    } finally {
        if ($preserve) {
            foreach ($dir in [IO.Directory]::GetDirectories($kit, 'run-*')) { [IO.Directory]::Delete($dir, $true) }
        } else {
            [IO.Directory]::Delete($kit, $true)
        }
    }
    # A failed check already printed its report. Keep the interactive shell alive.
    $global:LASTEXITCODE = $code
    if ($code -ne 0 -and [Environment]::GetCommandLineArgs() -contains '-NonInteractive') { exit $code }
} @args
