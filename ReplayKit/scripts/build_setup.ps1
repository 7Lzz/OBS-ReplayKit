# build the native rust setup installer (OBSReplayKit.exe) and embed assets.bundle.zip as the Win32 RCDATA resource ASSETS_BUNDLE_ZIP
param(
    [Parameter(Mandatory = $true)][ValidateSet('release', 'dist')][string]$CargoProfile,
    [Parameter(Mandatory = $true)][string]$BundleZip,
    [Parameter(Mandatory = $true)][string]$OutExe
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'build_layout.ps1')

$repoRoot = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $repoRoot 'Cargo.toml'
$targetTriple = 'x86_64-pc-windows-msvc'
$releaseDir = Join-Path $ReplayKitCache "rust\target\$targetTriple\$CargoProfile"
Assert-BuildPath $OutExe
Assert-BuildPath $BundleZip

if (-not (Test-Path -LiteralPath $BundleZip -PathType Leaf) -or (Get-Item -LiteralPath $BundleZip).Length -lt 4MB) {
    throw "Asset bundle zip is missing or too small: $BundleZip"
}

$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
$cargo = if ($cargoCmd) { $cargoCmd.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
if (-not (Test-Path -LiteralPath $cargo -PathType Leaf)) {
    throw 'Rust cargo executable not found. Install the Rust MSVC toolchain (rustup) and retry.'
}
$cargoBin = Split-Path -Parent $cargo
if ($env:PATH -notlike "*$cargoBin*") { $env:PATH = "$cargoBin;$env:PATH" }

# link the CRT statically so the installer runs on a fresh Windows PC before the VC++ redistributable is installed
$prevRustFlags = $env:RUSTFLAGS
$env:RUSTFLAGS = if ($prevRustFlags) { "$prevRustFlags -C target-feature=+crt-static" } else { '-C target-feature=+crt-static' }
Push-Location $repoRoot
try {
    & $cargo build --profile $CargoProfile --target $targetTriple -p replaykit-setup --manifest-path $manifest
    if ($LASTEXITCODE -ne 0) { throw 'Rust setup build failed.' }
} finally {
    Pop-Location
    if ($null -eq $prevRustFlags) { Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue } else { $env:RUSTFLAGS = $prevRustFlags }
}

$exeSrc = Join-Path $releaseDir 'OBSReplayKit.exe'
if (-not (Test-Path -LiteralPath $exeSrc -PathType Leaf)) {
    throw 'Rust setup build is missing OBSReplayKit.exe.'
}

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $OutExe) | Out-Null
Copy-Item -LiteralPath $exeSrc -Destination $OutExe -Force

# embed assets.bundle.zip as an RCDATA resource named ASSETS_BUNDLE_ZIP while keeping icon, manifest, and version info intact
if (-not ('ReplayKitResourceEmbedder' -as [type])) {
    Add-Type -TypeDefinition @"
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;

public static class ReplayKitResourceEmbedder {
    private static readonly IntPtr RT_RCDATA = new IntPtr(10);
    private const uint LOAD_LIBRARY_AS_DATAFILE = 0x00000002;

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr BeginUpdateResourceW(string pFileName, bool bDeleteExistingResources);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool UpdateResourceW(IntPtr hUpdate, IntPtr lpType, string lpName, ushort wLanguage, byte[] lpData, uint cbData);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool EndUpdateResourceW(IntPtr hUpdate, bool fDiscard);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr LoadLibraryExW(string lpLibFileName, IntPtr hFile, uint dwFlags);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool FreeLibrary(IntPtr hLibModule);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr FindResourceW(IntPtr hModule, string lpName, IntPtr lpType);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint SizeofResource(IntPtr hModule, IntPtr hResInfo);

    public static void EmbedAndVerify(string exePath, string bundlePath, string resourceName) {
        byte[] data = File.ReadAllBytes(bundlePath);
        IntPtr hUpdate = BeginUpdateResourceW(exePath, false);
        if (hUpdate == IntPtr.Zero) {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "BeginUpdateResourceW failed.");
        }
        bool committed = false;
        try {
            if (!UpdateResourceW(hUpdate, RT_RCDATA, resourceName, 0, data, (uint)data.Length)) {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "UpdateResourceW failed.");
            }
            if (!EndUpdateResourceW(hUpdate, false)) {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "EndUpdateResourceW failed.");
            }
            committed = true;
        } finally {
            if (!committed) {
                EndUpdateResourceW(hUpdate, true);
            }
        }

        IntPtr hMod = LoadLibraryExW(exePath, IntPtr.Zero, LOAD_LIBRARY_AS_DATAFILE);
        if (hMod == IntPtr.Zero) {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "LoadLibraryExW verification failed.");
        }
        try {
            IntPtr hRes = FindResourceW(hMod, resourceName, RT_RCDATA);
            if (hRes == IntPtr.Zero) {
                throw new InvalidOperationException("Embedded resource " + resourceName + " not found after update.");
            }
            uint size = SizeofResource(hMod, hRes);
            if (size != (uint)data.Length) {
                throw new InvalidOperationException("Embedded resource size mismatch: expected " + data.Length + ", got " + size + ".");
            }
        } finally {
            FreeLibrary(hMod);
        }
    }
}
"@
}

[ReplayKitResourceEmbedder]::EmbedAndVerify($OutExe, $BundleZip, 'ASSETS_BUNDLE_ZIP')
Write-Host "    Embedded ASSETS_BUNDLE_ZIP into $OutExe."
