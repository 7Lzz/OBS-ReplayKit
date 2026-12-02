# build directory layout shared by all build scripts; everything generated lands under the gitignored build\ directory beside ReplayKit\
$BuildLayoutFile = $PSCommandPath
$ReplayKitBuildRoot = [IO.Path]::GetFullPath((Join-Path (Split-Path -Parent $PSScriptRoot) '..\build')).TrimEnd('\')
$ReplayKitPayload = Join-Path $ReplayKitBuildRoot 'payload'
$ReplayKitPlugins = Join-Path $ReplayKitPayload 'plugins'
$ReplayKitCache = Join-Path $ReplayKitBuildRoot 'cache'
$ReplayKitGenerated = Join-Path $ReplayKitCache 'generated'
$ReplayKitDependencies = Join-Path $ReplayKitCache 'dependencies'
$ReplayKitNative = Join-Path $ReplayKitCache 'native'

function Assert-BuildPath([string]$path) {
    $directory = [IO.Path]::GetFullPath($path).TrimEnd('\')
    while ($directory -and (Split-Path -Parent $directory)) {
        if ((Test-Path -LiteralPath $directory) -and
            ((Get-Item -LiteralPath $directory -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Build paths cannot use junctions or symlinks: $directory"
        }
        $directory = Split-Path -Parent $directory
    }
}

function Remove-WorkDirectory([string]$workDir, [string]$path) {
    $root = [IO.Path]::GetFullPath($workDir).TrimEnd('\') + '\'
    $target = [IO.Path]::GetFullPath($path).TrimEnd('\')
    if (-not $target.StartsWith($root, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Build cleanup is outside the work directory: $target"
    }
    Assert-BuildPath $target
    if (Test-Path -LiteralPath $target) { Remove-Item -LiteralPath $target -Recurse -Force }
}
