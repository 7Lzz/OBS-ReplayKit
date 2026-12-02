# packs the release payload into build/cache/setup/assets.bundle.zip; the bundle layout is what the installer and the updater of every earlier release read (obs-studio\ mirrors %APPDATA%\obs-studio\), so only the source side of this map ever changes
param(
    [string]$BundleZip
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'build_layout.ps1')
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$repoRoot = Split-Path -Parent $PSScriptRoot
$layoutPath = Join-Path $ReplayKitGenerated 'bundle_layout.json'
if (-not (Test-Path -LiteralPath $layoutPath -PathType Leaf)) {
    throw "bundle_layout.json is missing -- scripts/sync_shared.ps1 writes it from shared/src/values.rs, and build.bat runs that first."
}
$b = Get-Content -LiteralPath $layoutPath -Raw | ConvertFrom-Json
if ([string]::IsNullOrWhiteSpace($b.BangoCatZipPrefix) -or [string]::IsNullOrWhiteSpace($b.ShaderfilterZip) -or [string]::IsNullOrWhiteSpace($b.ReplayKitFolder)) {
    throw "bundle_layout.json is incomplete -- scripts/sync_shared.ps1 writes it, and build.bat runs that first."
}

$rkFolder = [string]$b.ReplayKitFolder
$stageDir = Join-Path $ReplayKitCache 'setup\assets-bundle'
$zipStageDir = Join-Path $ReplayKitCache 'setup\assets-zips'
if ([string]::IsNullOrWhiteSpace($BundleZip)) {
    $BundleZip = Join-Path $ReplayKitCache 'setup\assets.bundle.zip'
}
foreach ($p in $stageDir, $zipStageDir, $BundleZip) { Assert-BuildPath $p }

$requiredPayload = @(
    (Join-Path $ReplayKitPayload 'version.json'),
    (Join-Path $ReplayKitPlugins 'replaykit.dll'),
    (Join-Path $ReplayKitPayload 'helper\OBSReplayKit.exe'),
    (Join-Path $ReplayKitPayload 'helper\replaykit_helper.dll'),
    (Join-Path $ReplayKitPayload 'share-window\ReplayKitShare.exe')
)
foreach ($f in $requiredPayload) {
    if (-not (Test-Path -LiteralPath $f -PathType Leaf)) {
        throw "A built part of the payload is missing from build/payload ($f) -- run build.bat so the release exe does not ship without it."
    }
}

$requiredOverlay = @(
    (Join-Path $ReplayKitPlugins 'input-overlay\input-overlay.dll'),
    (Join-Path $ReplayKitPlugins 'input-overlay\SDL3.dll'),
    (Join-Path $ReplayKitPlugins 'input-overlay\uiohook.dll'),
    (Join-Path $ReplayKitPlugins 'input-overlay\data\LICENSE')
)
foreach ($f in $requiredOverlay) {
    if (-not (Test-Path -LiteralPath $f -PathType Leaf)) {
        throw "The input-overlay build is missing its plugin, runtime dependencies, or data ($f)."
    }
}

$wcaDllPath = Join-Path $ReplayKitPlugins ("win-capture-audio\" + $b.WinCaptureAudioDll)
$vbCablePath = Join-Path $repoRoot ("vendor\vb-cable\" + $b.VbCablePack)
$shaderfilterPath = Join-Path $repoRoot ("plugins\obs-shaderfilter\" + $b.ShaderfilterZip)
foreach ($f in $wcaDllPath, $vbCablePath, $shaderfilterPath) {
    if (-not (Test-Path -LiteralPath $f -PathType Leaf)) {
        throw "A plugin file the release bundles is missing ($f) -- the release exe would ship without it."
    }
}

# per-user runtime files that can turn up in the working tree and must never ship, whichever folder they land in
$privateNames = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
foreach ($n in @(
    'auth.dat', 'auth_cookies.txt', 'cookies.txt', 'helper_config.json',
    'clips_db.json', 'clips_index.json', 'edit_drafts.json', 'deleted_history.json',
    'profile_picture.png', 'game_mappings.json', 'notifications.json',
    'window_state.ini', 'hotkey_capture_signal.json', 'auth.jar', '.env'
)) { [void]$privateNames.Add($n) }

function Test-ExcludedFile([string]$fullPath, [string]$repoDir) {
    $name = [IO.Path]::GetFileName($fullPath)
    $ext = [IO.Path]::GetExtension($fullPath)
    if ($ext -ieq '.pdb' -or $ext -ieq '.log' -or $ext -ieq '.session') { return $true }
    if ($privateNames.Contains($name)) { return $true }
    if ($name.StartsWith('share_cover_', [StringComparison]::OrdinalIgnoreCase)) { return $true }
    if ($name.StartsWith('.env.', [StringComparison]::OrdinalIgnoreCase)) { return $true }
    if ($fullPath -match '(?i)\\(themes-user|game-icons)\\') { return $true }
    $userIcons = (Join-Path $repoDir 'resources\icons\user\')
    if ($fullPath.StartsWith($userIcons, [StringComparison]::OrdinalIgnoreCase)) { return $true }
    $rkTheme = Join-Path $repoDir 'ui\rk-theme.css'
    if ($fullPath -ieq $rkTheme) { return $true }
    return $false
}

function Copy-TreeFiltered([string]$srcRoot, [string]$dstRoot, [scriptblock]$extraExclude = $null) {
    $srcFull = [IO.Path]::GetFullPath($srcRoot).TrimEnd('\') + '\'
    if (-not (Test-Path -LiteralPath $srcRoot -PathType Container)) { return 0 }
    $count = 0
    foreach ($item in (Get-ChildItem -LiteralPath $srcRoot -Recurse -File)) {
        if (Test-ExcludedFile $item.FullName $repoRoot) { continue }
        if ($null -ne $extraExclude -and (& $extraExclude $item.FullName)) { continue }
        $rel = $item.FullName.Substring($srcFull.Length)
        $dest = Join-Path $dstRoot $rel
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest) | Out-Null
        Copy-Item -LiteralPath $item.FullName -Destination $dest -Force
        $count++
    }
    return $count
}

function Copy-OneFile([string]$src, [string]$dstDir) {
    New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
    Copy-Item -LiteralPath $src -Destination (Join-Path $dstDir (Split-Path -Leaf $src)) -Force
}

function New-ZipFromDir([string]$srcDir, [string]$destZip) {
    if (Test-Path -LiteralPath $destZip) { Remove-Item -LiteralPath $destZip -Force }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $destZip) | Out-Null
    $base = [IO.Path]::GetFullPath($srcDir).TrimEnd('\') + '\'
    $zip = [IO.Compression.ZipFile]::Open($destZip, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in (Get-ChildItem -LiteralPath $srcDir -Recurse -File | Sort-Object FullName)) {
            $entryName = $file.FullName.Substring($base.Length).Replace('\', '/')
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $file.FullName, $entryName, [IO.Compression.CompressionLevel]::Optimal)
        }
    } finally {
        $zip.Dispose()
    }
}

Remove-WorkDirectory $ReplayKitCache $stageDir
Remove-WorkDirectory $ReplayKitCache $zipStageDir
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

try {
    $rkStage = Join-Path $stageDir "obs-studio\$rkFolder"
    $uiHelperJs = Join-Path $repoRoot 'ui\helper-endpoint.js'
    [void](Copy-TreeFiltered (Join-Path $repoRoot 'ui') (Join-Path $rkStage 'obs-custom-dock') { param($p) $p -ieq $uiHelperJs })
    Copy-OneFile (Join-Path $ReplayKitGenerated 'helper-endpoint.js') (Join-Path $rkStage 'obs-custom-dock')

    $helperDst = Join-Path $rkStage 'scripts\helper'
    Copy-OneFile (Join-Path $ReplayKitPayload 'helper\OBSReplayKit.exe') $helperDst
    Copy-OneFile (Join-Path $ReplayKitPayload 'helper\replaykit_helper.dll') $helperDst
    Copy-OneFile (Join-Path $repoRoot 'apps\helper\obs-replaykit.ico') $helperDst

    Copy-OneFile (Join-Path $ReplayKitPayload 'share-window\ReplayKitShare.exe') (Join-Path $rkStage 'share-window')

    [void](Copy-TreeFiltered (Join-Path $repoRoot 'resources\icons') (Join-Path $rkStage 'icons'))
    [void](Copy-TreeFiltered (Join-Path $repoRoot 'resources\fonts') (Join-Path $rkStage 'fonts'))
    [void](Copy-TreeFiltered (Join-Path $repoRoot 'resources\sounds') (Join-Path $rkStage 'sounds'))
    [void](Copy-TreeFiltered (Join-Path $repoRoot 'resources\data') (Join-Path $rkStage 'data'))

    Copy-OneFile (Join-Path $repoRoot 'config\replaykit_settings.json') $rkStage
    Copy-OneFile (Join-Path $ReplayKitPayload 'version.json') $rkStage
    [void](Copy-TreeFiltered (Join-Path $repoRoot 'config\obs') (Join-Path $stageDir 'obs-studio'))

    Copy-OneFile (Join-Path $repoRoot 'config\obs-versions.json') $stageDir
    Copy-OneFile $shaderfilterPath $stageDir
    Copy-OneFile (Join-Path $ReplayKitPlugins 'replaykit.dll') (Join-Path $stageDir 'obs-plugins\replaykit\bin\64bit')

    & python -B (Join-Path $repoRoot 'tools\i18n\messages.py') --output (Join-Path $rkStage 'locale\messages') --dock (Join-Path $rkStage 'obs-custom-dock')
    if ($LASTEXITCODE -ne 0) { throw 'Message catalog validation/packaging failed.' }

    # the process host sits flat in build\payload\process-host\<version>\; its manifest says where each file installs, and the bundle keeps that layout
    & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'stage_process_host.ps1') -Stage (Join-Path $stageDir 'process-host-roles')
    if ($LASTEXITCODE -ne 0) { throw 'Process host staging failed.' }

    # plugin files are kept loose in the repo and zipped here by the names and folders of shared/src/values.rs, the same constants the installer reads them back with
    $bangoCount = Copy-TreeFiltered (Join-Path $repoRoot 'plugins\bango-cat') (Join-Path $zipStageDir ("bango-cat\" + $b.BangoCatZipPrefix))
    # the alternative mice are paint.net sources and previews no layout of shared/src/input_overlay_layout.rs uses, so they stay in the vendor folder and out of the release
    $altMiceDir = (Join-Path $repoRoot 'vendor\input-overlay-presets\mouse\alternative\')
    $presetCount = Copy-TreeFiltered (Join-Path $repoRoot 'vendor\input-overlay-presets') (Join-Path $zipStageDir ("presets\" + $b.PresetsZipRoot)) {
        param($p) $p.StartsWith($altMiceDir, [StringComparison]::OrdinalIgnoreCase)
    }
    Copy-OneFile $wcaDllPath (Join-Path $zipStageDir ("wca\" + $b.WinCaptureAudioDllDir))
    $wcaDataCount = Copy-TreeFiltered (Join-Path $ReplayKitPlugins 'win-capture-audio') (Join-Path $zipStageDir ("wca\" + $b.WinCaptureAudioDataDir)) {
        param($p) $p -ieq $wcaDllPath
    }
    $overlayCount = Copy-TreeFiltered (Join-Path $ReplayKitPlugins 'input-overlay') (Join-Path $zipStageDir ("overlay\" + $b.InputOverlayZipRoot))
    Copy-OneFile $vbCablePath (Join-Path $zipStageDir 'installers')

    if ($bangoCount -eq 0 -or $presetCount -eq 0 -or $wcaDataCount -eq 0 -or $overlayCount -eq 0) {
        throw 'A plugin folder the release zips is missing or empty -- the release exe would ship without it.'
    }

    New-ZipFromDir (Join-Path $zipStageDir 'bango-cat') (Join-Path $stageDir $b.BangoCatZip)
    New-ZipFromDir (Join-Path $zipStageDir 'presets') (Join-Path $stageDir $b.PresetsZip)
    New-ZipFromDir (Join-Path $zipStageDir 'wca') (Join-Path $stageDir $b.WinCaptureAudioZip)
    New-ZipFromDir (Join-Path $zipStageDir 'overlay') (Join-Path $stageDir $b.InputOverlayZip)
    New-ZipFromDir (Join-Path $zipStageDir 'installers') (Join-Path $stageDir $b.InstallersZip)

    New-ZipFromDir $stageDir $BundleZip
    if (-not (Test-Path -LiteralPath $BundleZip -PathType Leaf) -or (Get-Item -LiteralPath $BundleZip).Length -lt 4MB) {
        throw 'Embedded asset bundle is missing or smaller than expected.'
    }
    $bundleSize = (Get-Item -LiteralPath $BundleZip).Length
    Write-Host "    Packed asset bundle ($bundleSize bytes)."
} finally {
    Remove-WorkDirectory $ReplayKitCache $zipStageDir
    Remove-WorkDirectory $ReplayKitCache $stageDir
}
