# Same source as the release workflows. Never splice unchecked text into Blood or C.
$manifest = [IO.File]::ReadAllText("$PSScriptRoot/../Cargo.toml")
$section = [regex]::Match($manifest, '(?ms)^\[workspace\.package\](.*?)(?:^\[|\z)').Groups[1].Value
$version = [regex]::Match($section, '(?m)^version = "([0-9]+\.[0-9]+\.[0-9]+)"[ \t]*\r?$').Groups[1].Value
if (-not $version) { throw 'workspace.package.version must be X.Y.Z' }
$version
