# build the native rust helper (OBSReplayKit.exe stub + replaykit_helper.dll + WebView2Loader.dll); the cargo profile is release for a development build and dist for a release build.
param([Parameter(Mandatory = $true)][ValidateSet('release', 'dist')][string]$CargoProfile)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'build_layout.ps1')
$repoRoot = Split-Path -Parent $PSScriptRoot
$projectDir = Join-Path $repoRoot 'apps\helper'
$manifest = Join-Path $projectDir 'Cargo.toml'
$outDir = Join-Path $ReplayKitPayload 'helper'
$releaseDir = Join-Path $ReplayKitCache "helper\target\$CargoProfile"
$stampPath = Join-Path $ReplayKitCache 'helper\helper-build.json'
Assert-BuildPath $outDir
Assert-BuildPath $stampPath
$requiredFiles = @('OBSReplayKit.exe', 'replaykit_helper.dll', 'WebView2Loader.dll')

function Fingerprint([string[]]$paths) {
    return (@($paths | Sort-Object | ForEach-Object {
        if (-not (Test-Path -LiteralPath $_ -PathType Leaf)) { "missing:$_" }
        else { "$_`t$((Get-FileHash -LiteralPath $_ -Algorithm SHA256).Hash)" }
    }) -join "`n")
}

$sourceFiles = Get-ChildItem -LiteralPath $projectDir -Recurse -File |
    Where-Object { $_.FullName -notmatch '\\target\\' -and $_.Extension -in '.rs', '.toml', '.lock', '.ico', '.manifest', '.bin' }
$inputs = @($sourceFiles.FullName) + @(
    $PSCommandPath,
    $BuildLayoutFile,
    (Join-Path $repoRoot 'version.json'),
    (Join-Path $ReplayKitGenerated 'Version.props'),
    (Join-Path $ReplayKitGenerated 'helper_shared_values.rs')
)
$outputs = @($requiredFiles | ForEach-Object { Join-Path $outDir $_ })
# the profile is part of the input, so switching between a development and a release build always builds again
$inputHash = "profile:$CargoProfile`n" + (Fingerprint $inputs)
$outputHash = Fingerprint $outputs
if (Test-Path -LiteralPath $stampPath) {
    $stamp = Get-Content -LiteralPath $stampPath -Raw | ConvertFrom-Json
    if ($stamp.inputs -eq $inputHash -and $stamp.outputs -eq $outputHash) {
        Write-Output 'Current: rust helper and all dependencies -- skipping rebuild.'
        exit 0
    }
}

$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
$cargo = if ($cargoCmd) { $cargoCmd.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
if (-not (Test-Path -LiteralPath $cargo -PathType Leaf)) {
    throw 'Rust cargo executable not found. Install the Rust MSVC toolchain (rustup) and retry.'
}
$cargoBin = Split-Path -Parent $cargo
if ($env:PATH -notlike "*$cargoBin*") { $env:PATH = "$cargoBin;$env:PATH" }

Push-Location $projectDir
try {
    & $cargo build --profile $CargoProfile --workspace --manifest-path $manifest
    if ($LASTEXITCODE -ne 0) { throw 'Rust helper build failed.' }
} finally {
    Pop-Location
}

$exeSrc = Join-Path $releaseDir 'OBSReplayKit.exe'
$dllSrc = Join-Path $releaseDir 'replaykit_helper.dll'
if (-not (Test-Path -LiteralPath $exeSrc -PathType Leaf)) { throw 'Rust helper build is missing OBSReplayKit.exe.' }
if (-not (Test-Path -LiteralPath $dllSrc -PathType Leaf)) { throw 'Rust helper build is missing replaykit_helper.dll.' }

$wvLoader = Get-ChildItem -LiteralPath (Join-Path $releaseDir 'build') -Recurse -Filter 'WebView2Loader.dll' -ErrorAction SilentlyContinue |
    Where-Object { $_.Directory.Name -eq 'x64' } |
    Sort-Object LastWriteTimeUtc -Descending |
    Select-Object -First 1
if (-not $wvLoader) { throw 'Rust helper build is missing x64 WebView2Loader.dll from webview2-com-sys.' }

New-Item -ItemType Directory -Force -Path $outDir | Out-Null
Copy-Item -LiteralPath $exeSrc -Destination (Join-Path $outDir 'OBSReplayKit.exe') -Force
Copy-Item -LiteralPath $dllSrc -Destination (Join-Path $outDir 'replaykit_helper.dll') -Force
Copy-Item -LiteralPath $wvLoader.FullName -Destination (Join-Path $outDir 'WebView2Loader.dll') -Force

foreach ($name in @('Newtonsoft.Json.dll', 'Microsoft.Web.WebView2.Core.dll', 'Microsoft.Web.WebView2.WinForms.dll', 'OBSReplayKit.exe.config')) {
    $obsolete = Join-Path $outDir $name
    if (Test-Path -LiteralPath $obsolete -PathType Leaf) { Remove-Item -LiteralPath $obsolete -Force }
}

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $stampPath) | Out-Null
@{ inputs = $inputHash; outputs = (Fingerprint $outputs) } | ConvertTo-Json |
    Set-Content -LiteralPath $stampPath -Encoding UTF8
Write-Output 'Built: rust helper (OBSReplayKit.exe + replaykit_helper.dll + WebView2Loader.dll).'
