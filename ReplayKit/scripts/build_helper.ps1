# build the native rust helper (OBSReplayKit.exe stub + replaykit_helper.dll, static CRT + static WebView2Loader); the cargo profile is release for a development build and dist for a release build.
param([Parameter(Mandatory = $true)][ValidateSet('release', 'dist')][string]$CargoProfile)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'build_layout.ps1')
$repoRoot = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $repoRoot 'Cargo.toml'
$helperDir = Join-Path $repoRoot 'apps\helper'
$sharedDir = Join-Path $repoRoot 'shared'
$outDir = Join-Path $ReplayKitPayload 'helper'
$targetTriple = 'x86_64-pc-windows-msvc'
$releaseDir = Join-Path $ReplayKitCache "rust\target\$targetTriple\$CargoProfile"
$stampPath = Join-Path $ReplayKitCache 'helper\helper-build.json'
Assert-BuildPath $outDir
Assert-BuildPath $stampPath
$requiredFiles = @('OBSReplayKit.exe', 'replaykit_helper.dll')

function Fingerprint([string[]]$paths) {
    return (@($paths | Sort-Object | ForEach-Object {
        if (-not (Test-Path -LiteralPath $_ -PathType Leaf)) { "missing:$_" }
        else { "$_`t$((Get-FileHash -LiteralPath $_ -Algorithm SHA256).Hash)" }
    }) -join "`n")
}

$helperFiles = Get-ChildItem -LiteralPath $helperDir -Recurse -File |
    Where-Object { $_.FullName -notmatch '\\target\\' -and $_.Extension -in '.rs', '.toml', '.ico', '.manifest', '.bin' }
$sharedFiles = Get-ChildItem -LiteralPath $sharedDir -Recurse -File |
    Where-Object { $_.Extension -in '.rs', '.toml' }
$inputs = @($helperFiles.FullName) + @($sharedFiles.FullName) + @(
    $PSCommandPath,
    $BuildLayoutFile,
    (Join-Path $repoRoot 'Cargo.toml'),
    (Join-Path $repoRoot 'Cargo.lock'),
    (Join-Path $repoRoot '.cargo\config.toml'),
    (Join-Path $repoRoot 'version.json')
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

# link the CRT statically so the helper stub and dll have zero VCRUNTIME140.dll dependency and share the same target cache as setup
$prevRustFlags = $env:RUSTFLAGS
$env:RUSTFLAGS = if ($prevRustFlags) { "$prevRustFlags -C target-feature=+crt-static" } else { '-C target-feature=+crt-static' }
Push-Location $repoRoot
try {
    & $cargo build --profile $CargoProfile --target $targetTriple -p replaykit-helper -p obs-replaykit --manifest-path $manifest
    if ($LASTEXITCODE -ne 0) { throw 'Rust helper build failed.' }
} finally {
    Pop-Location
    if ($null -eq $prevRustFlags) { Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue } else { $env:RUSTFLAGS = $prevRustFlags }
}

$exeSrc = Join-Path $releaseDir 'OBSReplayKit.exe'
$dllSrc = Join-Path $releaseDir 'replaykit_helper.dll'
if (-not (Test-Path -LiteralPath $exeSrc -PathType Leaf)) { throw 'Rust helper build is missing OBSReplayKit.exe.' }
if (-not (Test-Path -LiteralPath $dllSrc -PathType Leaf)) { throw 'Rust helper build is missing replaykit_helper.dll.' }

New-Item -ItemType Directory -Force -Path $outDir | Out-Null
Copy-Item -LiteralPath $exeSrc -Destination (Join-Path $outDir 'OBSReplayKit.exe') -Force
Copy-Item -LiteralPath $dllSrc -Destination (Join-Path $outDir 'replaykit_helper.dll') -Force

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $stampPath) | Out-Null
@{ inputs = $inputHash; outputs = (Fingerprint $outputs) } | ConvertTo-Json |
    Set-Content -LiteralPath $stampPath -Encoding UTF8
Write-Output 'Built: rust helper (OBSReplayKit.exe + replaykit_helper.dll).'
