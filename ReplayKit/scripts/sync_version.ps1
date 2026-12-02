# writes build/payload/version.json from version.json in the ReplayKit folder, the one place the release version is set; build.bat runs it before every build, the Rust helper and setup build.rs scripts stamp the same file onto their Win32 version resources, and the installer writes the live version.json itself
$ErrorActionPreference = "Stop"

. (Join-Path $PSScriptRoot 'build_layout.ps1')
$repoRoot = Split-Path -Parent $PSScriptRoot
$sourcePath = Join-Path $repoRoot "version.json"
$outPath = Join-Path $ReplayKitPayload 'version.json'
Assert-BuildPath $outPath

if (-not (Test-Path -LiteralPath $sourcePath)) {
    throw "Missing version source: $sourcePath"
}
$source = [System.IO.File]::ReadAllText($sourcePath) | ConvertFrom-Json
$version = [string]$source.version
# up to four numbers, the most a windows file version holds
if ($version -notmatch '^\d{1,5}(\.\d{1,5}){0,3}$') {
    throw "The version in $sourcePath must be numbers joined by dots, like 1.4.3 (it is '$version')."
}

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $outPath) | Out-Null
$json = "{`r`n  ""version"": ""$version""`r`n}`r`n"
[System.IO.File]::WriteAllText($outPath, $json, [System.Text.UTF8Encoding]::new($false))

Write-Host "    ReplayKit version $version"
