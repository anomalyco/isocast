# Windows PowerShell 5.1 or pwsh 7. Pass flags with & ([scriptblock]::Create((irm ...))) --keep ...
& {
    $ErrorActionPreference = 'Stop'
    $PSNativeCommandUseErrorActionPreference = $false
    $base = '@BASE@'
    $archive = '@windows-x64@'
    $expected = '@windows-x64-sha@'
    $appArchive = '@windows-x64-app@'
    $appExpected = '@windows-x64-app-sha@'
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
    function Expand-Verified($url, $zip, $want, $dest) {
        Get-Kit $url $zip
        $hash = [Security.Cryptography.SHA256]::Create()
        $inputFile = [IO.File]::OpenRead($zip)
        try { $actual = [BitConverter]::ToString($hash.ComputeHash($inputFile)).Replace('-', '') }
        finally { $inputFile.Dispose(); $hash.Dispose() }
        if ($actual -ne $want) { throw 'Isocast archive checksum mismatch.' }
        [IO.Compression.ZipFile]::ExtractToDirectory($zip, $dest)
        [IO.File]::Delete($zip)
    }
    function Stop-KitProcesses($root) {
        $prefix = [IO.Path]::GetFullPath($root).TrimEnd('\') + '\'
        foreach ($proc in [Diagnostics.Process]::GetProcesses()) {
            try {
                if ($proc.Id -eq $PID) { continue }
                $exePath = $null
                try { $exePath = $proc.MainModule.FileName } catch { continue }
                if ($exePath -and $exePath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
                    try { $proc.Kill() } catch {}
                    try { $null = $proc.WaitForExit(2000) } catch {}
                }
            } finally { $proc.Dispose() }
        }
    }
    function Remove-KitDir($target) {
        if (-not [IO.Directory]::Exists($target)) { return }
        for ($try = 0; $try -lt 25; $try++) {
            try {
                [IO.Directory]::Delete($target, $true)
                return
            } catch {
                if (-not [IO.Directory]::Exists($target)) { return }
                if ($try -eq 2) {
                    try {
                        foreach ($f in [IO.Directory]::EnumerateFiles($target, '*', [IO.SearchOption]::AllDirectories)) {
                            try { [IO.File]::SetAttributes($f, [IO.FileAttributes]::Normal) } catch {}
                        }
                    } catch {}
                }
                [Threading.Thread]::Sleep(200)
            }
        }
        if ([IO.Directory]::Exists($target)) {
            [Console]::Error.WriteLine("Warning: could not remove locked temporary folder: $target")
        }
    }
    $handson = $args -ccontains '--hands-on'
    $kit = [IO.Path]::Combine([IO.Path]::GetTempPath(), 'ihw-' + [Guid]::NewGuid().ToString('N').Substring(0,16))
    $null = [IO.Directory]::CreateDirectory($kit)
    $preserve = $false
    try {
        [Console]::Error.WriteLine('Downloading Isocast edge (@COMMIT@)...')
        Expand-Verified "$base/$archive" ([IO.Path]::Combine($kit, 'kit.zip')) $expected $kit
        if ($handson) {
            [Console]::Error.WriteLine('Downloading Isocast desktop app (@COMMIT@)...')
            $appDir = [IO.Path]::Combine($kit, 'app')
            $null = [IO.Directory]::CreateDirectory($appDir)
            Expand-Verified "$base/$appArchive" ([IO.Path]::Combine($kit, 'app.zip')) $appExpected $appDir
        }
        & ([IO.Path]::Combine($kit, 'hwprobe.exe')) $kit @args
        $code = $LASTEXITCODE
        $preserve = (-not $handson) -and ($args -ccontains '--keep') -and ($code -in 0,1)
    } finally {
        Stop-KitProcesses $kit
        if ($preserve) {
            foreach ($dir in [IO.Directory]::GetDirectories($kit, 'run-*')) { Remove-KitDir $dir }
        } else {
            Remove-KitDir $kit
        }
    }
    # A failed check already printed its report. Keep the interactive shell alive.
    $global:LASTEXITCODE = $code
    if ($code -ne 0 -and [Environment]::GetCommandLineArgs() -contains '-NonInteractive') { exit $code }
} @args
