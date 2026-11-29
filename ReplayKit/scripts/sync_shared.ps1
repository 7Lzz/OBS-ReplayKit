# writes the values shared/ owns out for the native plugin, the controls dock and the setup csproj: the helper address from shared/HelperEndpoint.cs, the replaykit folder and its helper exe from shared/ReplayKitFolder.cs, the folder of the saved state from shared/StateLayout.cs and the plugin zip names from shared/BundleLayout.cs. build.bat runs it before every build, and a file is only rewritten when its text changes so the plugin build can still tell it is up to date
$ErrorActionPreference = "Stop"

. (Join-Path $PSScriptRoot 'build_layout.ps1')
$repoRoot = Split-Path -Parent $PSScriptRoot

function Read-Constant([string]$relativePath, [string]$pattern, [string]$what) {
    $path = Join-Path $repoRoot $relativePath
    if (-not (Test-Path -LiteralPath $path)) { throw "Missing $what source: $path" }
    $match = [regex]::Match((Get-Content -LiteralPath $path -Raw), $pattern)
    if (-not $match.Success) { throw "Could not read $what from $path" }
    return $match.Groups[1].Value
}

$helperHost = Read-Constant 'shared\HelperEndpoint.cs' 'const\s+string\s+Host\s*=\s*"([^"]+)"' 'the helper host'
$port = [int](Read-Constant 'shared\HelperEndpoint.cs' 'const\s+int\s+Port\s*=\s*(\d+)\s*;' 'the helper port')
$replaykitFolder = Read-Constant 'shared\ReplayKitFolder.cs' 'const\s+string\s+Name\s*=\s*"([^"]+)"' 'the replaykit folder'
$helperExe = Read-Constant 'shared\ReplayKitFolder.cs' 'const\s+string\s+HelperExe\s*=\s*@"([^"]+)"' 'the helper exe'
$stateFolder = Read-Constant 'shared\StateLayout.cs' 'const\s+string\s+Folder\s*=\s*"([^"]+)"' 'the state folder'
$tempFolder = Read-Constant 'shared\TempLayout.cs' 'const\s+string\s+Folder\s*=\s*"([^"]+)"' 'the temp folder'
$tempScratch = Read-Constant 'shared\TempLayout.cs' 'const\s+string\s+ScratchFolder\s*=\s*"([^"]+)"' 'the scratch folder'
$tempClipBuffer = Read-Constant 'shared\TempLayout.cs' 'const\s+string\s+ClipBufferFolder\s*=\s*"([^"]+)"' 'the clip buffer folder'
$tempLogs = Read-Constant 'shared\TempLayout.cs' 'const\s+string\s+LogsFolder\s*=\s*"([^"]+)"' 'the logs folder'
$shareLog = Read-Constant 'shared\TempLayout.cs' 'const\s+string\s+ShareWindowLogFile\s*=\s*"([^"]+)"' 'the share window log'
if ($shareLog -notmatch '^[a-z0-9][a-z0-9._-]{0,63}$') { throw "Share window log must be one plain file name, got '$shareLog'" }
# the share window names, in a header of their own that the share window includes and shared_values.hpp includes for the plugin, since an update ends a running window whose exe changed and a change elsewhere in shared/ must not rebuild it
$share = [ordered]@{}
foreach ($name in 'ExeName', 'Folder', 'PipeName', 'StateMappingName', 'FrameEventName', 'AudioEventName', 'InstanceMutexName', 'WindowClass') {
    $value = Read-Constant 'shared\ShareWindowLayout.cs' ('const\s+string\s+' + $name + '\s*=\s*"([^"]+)"\s*;') "the share window $name"
    if ($value -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$') { throw "Share window $name has an unexpected shape: '$value'" }
    $share[$name] = $value
}
$shareProtocol = [int](Read-Constant 'shared\ShareWindowLayout.cs' 'const\s+int\s+ProtocolVersion\s*=\s*(\d+)\s*;' 'the share window protocol')
$programPreviewMapping = Read-Constant 'shared\ProgramPreview.cs' 'const\s+string\s+MappingName\s*=\s*"([^"]+)"\s*;' 'the program preview mapping name'
$programPreviewBytes = [int](Read-Constant 'shared\ProgramPreview.cs' 'const\s+int\s+MappingBytes\s*=\s*(\d+)\s*;' 'the program preview mapping size')
$programPreviewHeader = [int](Read-Constant 'shared\ProgramPreview.cs' 'const\s+int\s+HeaderBytes\s*=\s*(\d+)\s*;' 'the program preview header size')
$programPreviewWidth = [int](Read-Constant 'shared\ProgramPreview.cs' 'const\s+int\s+Width\s*=\s*(\d+)\s*;' 'the program preview width')
$programPreviewQuality = [int](Read-Constant 'shared\ProgramPreview.cs' 'const\s+int\s+JpegQuality\s*=\s*(\d+)\s*;' 'the program preview jpeg quality')
# the mixer grouping id, in a header of its own in the process host folder, since the host fingerprints only its own folder and must rebuild when the id changes
$audioGroup = [guid](Read-Constant 'shared\AudioGroup.cs' 'const\s+string\s+ObsSessionGroup\s*=\s*"([0-9a-fA-F-]{36})"\s*;' 'the obs audio group')
$groupBytes = $audioGroup.ToByteArray()
$cppAudioGroup = '{{0x{0:x8}, 0x{1:x4}, 0x{2:x4}, {{{3}}}}}' -f [BitConverter]::ToUInt32($groupBytes, 0), [BitConverter]::ToUInt16($groupBytes, 4), [BitConverter]::ToUInt16($groupBytes, 6), (($groupBytes[8..15] | ForEach-Object { '0x{0:x2}' -f $_ }) -join ', ')
$cppShare = ($share.Keys | ForEach-Object { "inline constexpr wchar_t kShareWindow$_[] = L`"$($share[$_])`";" }) -join "`n"
$localeCodes = (Read-Constant 'shared\LanguageMatch.cs' 'const\s+string\s+SupportedCodes\s*=\s*"([^"]+)"' 'the supported languages') -split ','
foreach ($code in $localeCodes) {
    if ($code -cnotmatch '^[a-z]{2,3}-[A-Za-z]{2,4}$') { throw "Unexpected locale code: $code" }
}
$cppLocales = ($localeCodes | ForEach-Object { '"' + $_ + '"' }) -join ', '

# every consumer pastes these into code or into a path, so anything outside the expected shape is refused
if ($helperHost -notmatch '^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$') { throw "Helper host must be a loopback address, got '$helperHost'" }
if ($port -lt 1024 -or $port -gt 65535) { throw "Helper port must be between 1024 and 65535, got $port" }
if ($replaykitFolder -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,31}$') { throw "ReplayKit folder must be one plain folder name, got '$replaykitFolder'" }
if ($helperExe -notmatch '^([A-Za-z0-9][A-Za-z0-9._-]*\\)+[A-Za-z0-9][A-Za-z0-9._-]*\.exe$') { throw "Helper exe must be a plain relative path, got '$helperExe'" }
$cppHelperExe = $helperExe.Replace('\', '\\')
if ($stateFolder -notmatch '^[a-z0-9][a-z0-9-]{0,31}$') { throw "State folder must be one plain folder name, got '$stateFolder'" }
$roleHostStopped = Read-Constant 'shared\StateLayout.cs' 'const\s+string\s+RoleHostStoppedFile\s*=\s*"([^"]+)"' 'the role host stop file'
if ($roleHostStopped -notmatch '^[a-z0-9][a-z0-9._-]{0,63}$') { throw "Role host stop file must be one plain file name, got '$roleHostStopped'" }
$obsArgs = Read-Constant 'shared\ObsLaunch.cs' 'const\s+string\s+Arguments\s*=\s*"([^"]+)"' 'the obs launch arguments'
if ($obsArgs -notmatch '^(--[a-z0-9-]+(=[A-Za-z0-9-]+)?)( --[a-z0-9-]+(=[A-Za-z0-9=-]+)?)*$') { throw "OBS launch arguments must be plain switches, got '$obsArgs'" }
foreach ($name in $tempFolder, $tempScratch, $tempClipBuffer) { if ($name -notmatch '^[A-Za-z0-9][A-Za-z0-9-]{0,31}$') { throw "Temp folder must be one plain folder name, got '$name'" } }
$origin = "http://${helperHost}:$port"
# the game out of focus card, whose source the plugin registers and adds to the scenes and the capture switch script shows
$focusCardName = Read-Constant 'shared\OverlayScene.cs' 'const\s+string\s+FocusCardSourceName\s*=\s*"([^"]+)"\s*;' 'the focus card source name'
$sceneModuleKey = Read-Constant 'shared\OverlayScene.cs' 'const\s+string\s+SceneModuleKey\s*=\s*"([^"]+)"\s*;' 'the scene module key'
$uploadHotkeyKey = Read-Constant 'shared\OverlayScene.cs' 'const\s+string\s+UploadHotkeyKey\s*=\s*"([^"]+)"\s*;' 'the upload hotkey key'
$focusCardKind = Read-Constant 'shared\OverlayScene.cs' 'const\s+string\s+FocusCardSourceKind\s*=\s*"([^"]+)"\s*;' 'the focus card source kind'
if ($focusCardName -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$') { throw "Focus card source name has an unexpected shape: '$focusCardName'" }
if ($focusCardKind -notmatch '^[a-z0-9][a-z0-9_-]{0,63}$') { throw "Focus card source kind has an unexpected shape: '$focusCardKind'" }
# the three captures the capture switch of the plugin shows one at a time and the focus card covers
$captures = [ordered]@{}
foreach ($kind in 'Display', 'Game', 'Window') {
    $value = Read-Constant 'shared\OverlayScene.cs' ('const\s+string\s+' + $kind + 'CaptureSourceName\s*=\s*"([^"]+)"\s*;') "the $kind capture source name"
    if ($value -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$') { throw "$kind capture source name has an unexpected shape: '$value'" }
    $captures[$kind] = $value
}
# the three audio sources of the scene collection whose monitoring and program lists the plugin keeps
$audioSources = [ordered]@{}
foreach ($kind in 'Mic', 'DesktopAudio', 'DiscordAudio') {
    $value = Read-Constant 'shared\OverlayScene.cs' ('const\s+string\s+' + $kind + 'SourceName\s*=\s*"([^"]+)"\s*;') "the $kind source name"
    if ($value -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._()-]{0,63}$') { throw "$kind source name has an unexpected shape: '$value'" }
    $audioSources[$kind] = $value
}
# every discord build, which the plugin keeps in the program lists of the desktop and discord audio sources
$discordList = Read-Constant 'shared\DesktopAudioExclusions.cs' 'DiscordPrograms\s*=\s*\{([^}]*)\}' 'the discord programs'
$discordPrograms = @([regex]::Matches($discordList, '"([^"]+)"') | ForEach-Object { $_.Groups[1].Value })
if ($discordPrograms.Count -eq 0) { throw "shared\DesktopAudioExclusions.cs names no discord program" }
foreach ($program in $discordPrograms) { if ($program -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}\.exe$') { throw "Discord program has an unexpected shape: '$program'" } }
$cppDiscordPrograms = ($discordPrograms | ForEach-Object { '"' + $_ + '"' }) -join ', '
# the input overlay sources the plugin groups and hides together, their group, and the source kind of the bongo cat it registers
$overlayNames = [ordered]@{}
foreach ($name in 'WasdSourceName', 'MouseSourceName', 'InputOverlayGroupName', 'BongoSourceKind', 'LegacyBongoSourceKind', 'InputOverlaySourceKind') {
    $value = Read-Constant 'shared\OverlayScene.cs' ('const\s+string\s+' + $name + '\s*=\s*"([^"]+)"\s*;') "the $name"
    if ($value -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$') { throw "$name has an unexpected shape: '$value'" }
    $overlayNames[$name] = $value
}
# the windows the plugin makes beside obs, with the titles the helper finds them by and their smallest sizes
$windows = [ordered]@{}
foreach ($name in 'Settings', 'Clips', 'Setup') {
    $title = Read-Constant 'shared\WindowLayout.cs' ('const\s+string\s+' + $name + 'Title\s*=\s*"([^"]+)"\s*;') "the $name window title"
    if ($title -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$') { throw "$name window title has an unexpected shape: '$title'" }
    $width = [int](Read-Constant 'shared\WindowLayout.cs' ('const\s+int\s+' + $name + 'MinWidth\s*=\s*(\d+)\s*;') "the $name window width")
    $height = [int](Read-Constant 'shared\WindowLayout.cs' ('const\s+int\s+' + $name + 'MinHeight\s*=\s*(\d+)\s*;') "the $name window height")
    if ($width -lt 200 -or $height -lt 200) { throw "$name window minimum size is too small: ${width}x$height" }
    $windows[$name] = @{ Title = $title; Width = $width; Height = $height }
}
# the pipe the plugin serves for the helper, and the longest line it takes
$ipcPipe = Read-Constant 'shared\IpcPipe.cs' 'const\s+string\s+Name\s*=\s*"([^"]+)"\s*;' 'the ipc pipe name'
if ($ipcPipe -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$') { throw "IPC pipe name has an unexpected shape: '$ipcPipe'" }
$ipcLineBytes = [int](Read-Constant 'shared\IpcPipe.cs' 'const\s+int\s+MaxLineBytes\s*=\s*(\d+)\s*;' 'the ipc line limit')
if ($ipcLineBytes -lt 1024 -or $ipcLineBytes -gt 1048576) { throw "IPC line limit is out of range: $ipcLineBytes" }
# the video encoders obs registers, which the plugin falls back to when the profile names one that did not load
$encoders = [ordered]@{}
foreach ($name in 'NvencH264', 'NvencHevc', 'AmfH264', 'AmfHevc', 'QsvH264', 'QsvHevc', 'X264') {
    $value = Read-Constant 'shared\Encoder.cs' ('const\s+string\s+' + $name + '\s*=\s*"([^"]+)"\s*;') "the $name encoder id"
    if ($value -notmatch '^[a-z0-9_]{1,63}$') { throw "Encoder id $name has an unexpected shape: '$value'" }
    $encoders[$name] = $value
}
$cppEncoders = ($encoders.Keys | ForEach-Object { "inline constexpr char kEncoder$_[] = `"$($encoders[$_])`";" }) -join "`n"
# the settings file the plugin reads before the helper is up, and the card the plugin draws for the share window with what the card may hold
$settingsFile = Read-Constant 'shared\StateLayout.cs' 'const\s+string\s+SettingsFile\s*=\s*"([^"]+)"\s*;' 'the settings file'
$helperConfigFile = Read-Constant 'shared\StateLayout.cs' 'const\s+string\s+HelperConfigFile\s*=\s*"([^"]+)"\s*;' 'the helper config file'
$shareCardFile = Read-Constant 'shared\StateLayout.cs' 'const\s+string\s+ShareCoverCardFile\s*=\s*"([^"]+)"\s*;' 'the share card file'
$profilePictureFile = Read-Constant 'shared\StateLayout.cs' 'const\s+string\s+ProfilePictureFile\s*=\s*"([^"]+)"\s*;' 'the profile picture file'
$windowStateFile = Read-Constant 'shared\StateLayout.cs' 'const\s+string\s+WindowStateFile\s*=\s*"([^"]+)"\s*;' 'the window state file'
foreach ($name in $settingsFile, $shareCardFile, $profilePictureFile, $windowStateFile) { if ($name -notmatch '^[a-z0-9][a-z0-9._-]{0,63}$') { throw "State file must be one plain file name, got '$name'" } }
# the browser dock of the controls page, which the plugin finds and keeps titled, and the repository the obs settings column links to
$controlsDock = [ordered]@{}
foreach ($name in 'Uuid', 'Title', 'LegacyTitle') {
    $controlsDock[$name] = Read-Constant 'shared\ControlsDock.cs' ('const\s+string\s+' + $name + '\s*=\s*"([^"]+)"\s*;') "the controls dock $name"
}
if ($controlsDock['Uuid'] -notmatch '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$') { throw "Controls dock uuid has an unexpected shape: '$($controlsDock['Uuid'])'" }
foreach ($name in 'Title', 'LegacyTitle') { if ($controlsDock[$name] -notmatch '^[A-Za-z][A-Za-z ]{0,63}$') { throw "Controls dock $name has an unexpected shape: '$($controlsDock[$name])'" } }
$repoOwner = Read-Constant 'shared\ReplayKitRepo.cs' 'const\s+string\s+Owner\s*=\s*"([^"]+)"\s*;' 'the repository owner'
$repoName = Read-Constant 'shared\ReplayKitRepo.cs' 'const\s+string\s+Name\s*=\s*"([^"]+)"\s*;' 'the repository name'
foreach ($name in $repoOwner, $repoName) { if ($name -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$') { throw "Repository part has an unexpected shape: '$name'" } }
$shareCardText = [int](Read-Constant 'shared\SettingLimits.cs' 'const\s+int\s+ShareCoverTextMaxLength\s*=\s*(\d+)\s*;' 'the share card text length')
if ($shareCardText -lt 1 -or $shareCardText -gt 1000) { throw "Share card text length is out of range: $shareCardText" }
$shareBackgrounds = @((Read-Constant 'shared\SettingLimits.cs' 'ShareCoverBackgrounds\s*=\s*\{([^}]*)\}' 'the share card backgrounds') -split ',' | ForEach-Object { $_.Trim().Trim('"') } | Where-Object { $_ })
foreach ($value in $shareBackgrounds) { if ($value -notmatch '^[a-z]{1,31}$') { throw "Share card background has an unexpected shape: '$value'" } }
if ($shareBackgrounds.Count -lt 1) { throw 'Could not read the share card backgrounds' }
$cppBackgrounds = ($shareBackgrounds | ForEach-Object { '"' + $_ + '"' }) -join ', '
# the app id the plugin gives the obs process, the one the helper shows its clip notifications under
$toastAppId = Read-Constant 'shared\ToastIdentity.cs' 'const\s+string\s+AppId\s*=\s*"([^"]+)"\s*;' 'the toast app id'
if ($toastAppId -notmatch '^[A-Za-z0-9][A-Za-z0-9.]{0,127}$') { throw "Toast app id has an unexpected shape: '$toastAppId'" }
$cppWindows = ($windows.Keys | ForEach-Object { "inline constexpr char k${_}WindowTitle[] = `"$($windows[$_].Title)`";`ninline constexpr int k${_}WindowMinWidth = $($windows[$_].Width);`ninline constexpr int k${_}WindowMinHeight = $($windows[$_].Height);" }) -join "`n"
# the old places of each state file, from the table of shared/StateLayout.cs, so the plugin looks where the helper and the installer look
$stateText = Get-Content -LiteralPath (Join-Path $repoRoot 'shared\StateLayout.cs') -Raw
$stateNames = @{}; foreach ($m in [regex]::Matches($stateText, 'const\s+string\s+(\w+File)\s*=\s*"([^"]+)"\s*;')) { $stateNames[$m.Groups[1].Value] = $m.Groups[2].Value }
$stateFolders = @{}; foreach ($m in [regex]::Matches($stateText, 'static\s+readonly\s+string\s+(\w+)\s*=\s*@?"([^"]*)"\s*;')) { $stateFolders[$m.Groups[1].Value] = $m.Groups[2].Value.Replace('\', '/') }
$oldPlaces = [ordered]@{}
foreach ($m in [regex]::Matches($stateText, 'new\s+Entry\s*\{\s*File\s*=\s*(\w+)\s*,\s*OldFolders\s*=\s*new\[\]\s*\{([^}]*)\}')) {
    $file = $stateNames[$m.Groups[1].Value]
    if (-not $file -or $file -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]*$') { throw "StateLayout entry $($m.Groups[1].Value) has no plain file name" }
    $places = @(foreach ($ref in ($m.Groups[2].Value -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ })) {
        if (-not $stateFolders.ContainsKey($ref)) { throw "StateLayout old folder $ref is not a plain literal" }
        $folder = $stateFolders[$ref]
        if ($folder -ne '' -and $folder -notmatch '^[a-z0-9][a-z0-9-]*(/[a-z0-9][a-z0-9-]*)*$') { throw "StateLayout old folder $ref has an unexpected shape: '$folder'" }
        if ($folder -eq '') { '' } else { $folder + '/' }
    })
    if ($places.Count -lt 1 -or $places.Count -gt 3) { throw "StateLayout entry $file needs one to three old folders" }
    $oldPlaces[$file] = $places
}
if ($oldPlaces.Count -lt 1) { throw 'Could not read the entries of shared/StateLayout.cs' }
$cppPlaces = ($oldPlaces.Keys | ForEach-Object { $list = @($oldPlaces[$_] | ForEach-Object { '"' + $_ + '"' }); while ($list.Count -lt 3) { $list += 'nullptr' }; "`t{`"" + $_ + '", {' + ($list -join ', ') + '}},' }) -join "`n"
function Write-Generated([string]$relativePath, [string]$text) {
    $path = Join-Path $ReplayKitGenerated $relativePath
    Assert-BuildPath $path
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $path) | Out-Null
    if ((Test-Path -LiteralPath $path) -and ([IO.File]::ReadAllText($path) -ceq $text)) { return }
    [IO.File]::WriteAllText($path, $text, [Text.UTF8Encoding]::new($false))
}

Write-Generated "share_window_values.hpp" @"
// generated by scripts/sync_shared.ps1 from shared/TempLayout.cs and shared/ShareWindowLayout.cs -- edit those files, not this one
#pragma once

namespace rk {

inline constexpr char kTempFolder[] = "$tempFolder";
inline constexpr char kTempLogsFolder[] = "$tempLogs";
inline constexpr wchar_t kShareWindowLogFile[] = L"$shareLog";
$cppShare
inline constexpr unsigned kShareWindowProtocolVersion = $shareProtocol;

} // namespace rk

"@

Write-Generated "obs_audio_group.hpp" @"
// generated by scripts/sync_shared.ps1 from shared/AudioGroup.cs -- edit that file, not this one
#pragma once

#include <guiddef.h>

inline constexpr GUID kObsAudioGroup = $cppAudioGroup;

"@

Write-Generated "replaykit_folder.hpp" @"
// generated by scripts/sync_shared.ps1 from shared/ReplayKitFolder.cs and shared/StateLayout.cs -- edit those files, not this one
#pragma once

inline constexpr wchar_t kReplayKitFolder[] = L"$replaykitFolder";
inline constexpr wchar_t kHelperExe[] = L"$cppHelperExe";
inline constexpr wchar_t kStateFolder[] = L"$stateFolder";
inline constexpr wchar_t kRoleHostStoppedFile[] = L"$roleHostStopped";

"@

Write-Generated "core\shared_values.hpp" @"
// generated by scripts/sync_shared.ps1 from shared/HelperEndpoint.cs, shared/IpcPipe.cs, shared/ReplayKitFolder.cs, shared/StateLayout.cs, shared/TempLayout.cs, shared/OverlayScene.cs, shared/DesktopAudioExclusions.cs, shared/ObsLaunch.cs, shared/WindowLayout.cs, shared/Encoder.cs, shared/SettingLimits.cs, shared/ToastIdentity.cs, shared/ControlsDock.cs, shared/ProgramPreview.cs and shared/ReplayKitRepo.cs, with the share window names from share_window_values.hpp -- edit those files, not this one
#pragma once

#include "share_window_values.hpp"

namespace rk {

inline constexpr char kHelperHost[] = "$helperHost";
inline constexpr int kHelperPort = $port;
inline constexpr wchar_t kIpcPipeName[] = L"\\\\.\\pipe\\$ipcPipe";
inline constexpr int kIpcMaxLineBytes = $ipcLineBytes;
inline constexpr char kSettingsFile[] = "$settingsFile";
inline constexpr char kHelperConfigFile[] = "$helperConfigFile";
inline constexpr char kShareCoverCardFile[] = "$shareCardFile";
inline constexpr char kProfilePictureFile[] = "$profilePictureFile";
inline constexpr char kWindowStateFile[] = "$windowStateFile";
inline constexpr char kControlsDockUuid[] = "$($controlsDock['Uuid'])";
inline constexpr char kControlsDockTitle[] = "$($controlsDock['Title'])";
inline constexpr char kControlsDockLegacyTitle[] = "$($controlsDock['LegacyTitle'])";
inline constexpr char kReplayKitRepoPage[] = "https://github.com/$repoOwner/$repoName";
inline constexpr int kShareCoverTextMaxLength = $shareCardText;
inline constexpr const char *kShareCoverBackgrounds[] = {$cppBackgrounds};
inline constexpr wchar_t kToastAppId[] = L"$toastAppId";
inline constexpr wchar_t kProgramPreviewMapping[] = L"Local\\$programPreviewMapping";
inline constexpr unsigned kProgramPreviewMappingBytes = $programPreviewBytes;
inline constexpr unsigned kProgramPreviewHeaderBytes = $programPreviewHeader;
inline constexpr int kProgramPreviewWidth = $programPreviewWidth;
inline constexpr int kProgramPreviewJpegQuality = $programPreviewQuality;
$cppEncoders
inline constexpr char kReplayKitFolder[] = "$replaykitFolder";
inline constexpr char kStateFolder[] = "$stateFolder";
inline constexpr char kTempScratchFolder[] = "$tempScratch";
inline constexpr char kTempClipBufferFolder[] = "$tempClipBuffer";
inline constexpr const char *kSupportedLocales[] = {$cppLocales};
inline constexpr char kFocusCardSourceName[] = "$focusCardName";
inline constexpr char kSceneModuleKey[] = "$sceneModuleKey";
inline constexpr char kUploadHotkeyKey[] = "$uploadHotkeyKey";
inline constexpr char kFocusCardSourceKind[] = "$focusCardKind";
inline constexpr char kDisplayCaptureSourceName[] = "$($captures['Display'])";
inline constexpr char kGameCaptureSourceName[] = "$($captures['Game'])";
inline constexpr char kWindowCaptureSourceName[] = "$($captures['Window'])";
inline constexpr char kObsLaunchArgs[] = "$obsArgs";
inline constexpr char kMicSourceName[] = "$($audioSources['Mic'])";
inline constexpr char kDesktopAudioSourceName[] = "$($audioSources['DesktopAudio'])";
inline constexpr char kDiscordAudioSourceName[] = "$($audioSources['DiscordAudio'])";
inline constexpr const char *kDiscordPrograms[] = {$cppDiscordPrograms};
inline constexpr char kWasdSourceName[] = "$($overlayNames['WasdSourceName'])";
inline constexpr char kMouseSourceName[] = "$($overlayNames['MouseSourceName'])";
inline constexpr char kInputOverlayGroupName[] = "$($overlayNames['InputOverlayGroupName'])";
inline constexpr char kBongoSourceKind[] = "$($overlayNames['BongoSourceKind'])";
inline constexpr char kLegacyBongoSourceKind[] = "$($overlayNames['LegacyBongoSourceKind'])";
inline constexpr char kInputOverlaySourceKind[] = "$($overlayNames['InputOverlaySourceKind'])";
$cppWindows

// the places each state file lived before the state folder, relative to the replaykit folder, newest first
struct StateOldPlaces {
	const char *file;
	const char *places[3];
};
inline constexpr StateOldPlaces kStateOldPlaces[] = {
$cppPlaces
};

} // namespace rk

"@

Write-Generated "helper-endpoint.js" @"
// generated by scripts/sync_shared.ps1 from shared/HelperEndpoint.cs -- edit that file, not this one
window.RK_HELPER_ORIGIN = "$origin";

"@

# the plugin zips of the release bundle, for the setup csproj that packs them; the installer reads the same constants
$bundle = [ordered]@{}
foreach ($name in 'BangoCatZip', 'BangoCatZipRoot', 'BangoCatPluginDir', 'PresetsZip', 'PresetsZipRoot', 'InputOverlayZip', 'InputOverlayZipRoot', 'WinCaptureAudioZip', 'WinCaptureAudioDllDir', 'WinCaptureAudioDll', 'WinCaptureAudioDataDir', 'InstallersZip', 'VbCablePack', 'ShaderfilterZip') {
    $value = Read-Constant 'shared\BundleLayout.cs' ('const\s+string\s+' + $name + '\s*=\s*"([^"]+)"\s*;') "the bundle name $name"
    $shape = if ($name -like '*Zip' -or $name -eq 'VbCablePack') { '^[A-Za-z0-9][A-Za-z0-9 ._-]*\.zip$' } elseif ($name -like '*Dll') { '^[A-Za-z0-9][A-Za-z0-9._-]*\.dll$' } else { '^([A-Za-z0-9][A-Za-z0-9 ._-]*/)+$' }
    if ($value -notmatch $shape -or $value -match '(^|/)\.\.?/') { throw "Bundle name $name has an unexpected shape: '$value'" }
    $bundle[$name] = $value.Replace('/', '\')
}
$bundle['BangoCatZipPrefix'] = $bundle['BangoCatZipRoot'] + $bundle['BangoCatPluginDir']
$bundle['ReplayKitFolder'] = $replaykitFolder
$properties = ($bundle.Keys | ForEach-Object { "    <$_>$([Security.SecurityElement]::Escape($bundle[$_]))</$_>" }) -join "`n"
Write-Generated "Bundle.props" @"
<Project>
  <!-- generated by scripts/sync_shared.ps1 from shared/BundleLayout.cs and shared/ReplayKitFolder.cs; edit those files, not this one -->
  <PropertyGroup>
$properties
  </PropertyGroup>
</Project>

"@

# generate helper_shared_values.rs for ReplayKit/apps/helper from ReplayKit/shared/*.cs so every constant has one owner
function To-RustConstName([string]$pascal) {
    return ([regex]::Replace($pascal, '([a-z0-9])([A-Z])', '$1_$2')).ToUpperInvariant()
}
function To-RustStr([string]$s) {
    return '"' + $s.Replace('\', '\\').Replace('"', '\"') + '"'
}
function Parse-CsConsts([string]$relPath, [string]$prefix) {
    $text = Get-Content -LiteralPath (Join-Path $repoRoot $relPath) -Raw
    $out = New-Object System.Collections.Generic.List[string]
    foreach ($m in [regex]::Matches($text, '(?:public|internal)\s+const\s+(string|int|double|bool)\s+(\w+)\s*=\s*([^;]+);')) {
        $ty = $m.Groups[1].Value; $name = $prefix + (To-RustConstName $m.Groups[2].Value); $raw = $m.Groups[3].Value.Trim()
        if ($ty -eq 'string') {
            if ($raw.StartsWith('@"') -and $raw.EndsWith('"')) { $val = $raw.Substring(2, $raw.Length - 3).Replace('""', '"') }
            elseif ($raw.StartsWith('"') -and $raw.EndsWith('"')) { $val = [regex]::Unescape($raw.Substring(1, $raw.Length - 2)) }
            else { continue }
            $out.Add("pub const ${name}: &str = $(To-RustStr $val);")
        } elseif ($ty -eq 'int') {
            $out.Add("pub const ${name}: i32 = $raw;")
        } elseif ($ty -eq 'double') {
            $v = if ($raw -notmatch '\.') { "$raw.0" } else { $raw }
            $out.Add("pub const ${name}: f64 = $v;")
        } elseif ($ty -eq 'bool') {
            $out.Add("pub const ${name}: bool = $raw;")
        }
    }
    foreach ($m in [regex]::Matches($text, '(?:public|internal)\s+static\s+readonly\s+string\[\]\s+(\w+)\s*=\s*\{([^}]*)\}\s*;')) {
        $name = $prefix + (To-RustConstName $m.Groups[1].Value)
        $elems = @([regex]::Matches($m.Groups[2].Value, '"([^"]*)"') | ForEach-Object { To-RustStr $_.Groups[1].Value })
        if ($elems.Count -gt 0) {
            $out.Add("pub const ${name}: &[&str] = &[$($elems -join ', ')];")
        }
    }
    return $out
}

$rsLines = New-Object System.Collections.Generic.List[string]
$rsLines.Add('// generated by scripts/sync_shared.ps1 from ReplayKit/shared/*.cs -- edit those files, not this one')
$rsLines.Add('')
$rsModules = @(
    @('shared\HelperEndpoint.cs', 'HELPER_ENDPOINT_'),
    @('shared\IpcPipe.cs', 'IPC_PIPE_'),
    @('shared\ReplayKitFolder.cs', 'REPLAYKIT_FOLDER_'),
    @('shared\ReplayKitRepo.cs', 'REPLAYKIT_REPO_'),
    @('shared\StateLayout.cs', 'STATE_LAYOUT_'),
    @('shared\TempLayout.cs', 'TEMP_LAYOUT_'),
    @('shared\ShareWindowLayout.cs', 'SHARE_WINDOW_'),
    @('shared\ProgramPreview.cs', 'PROGRAM_PREVIEW_'),
    @('shared\WindowLayout.cs', 'WINDOW_LAYOUT_'),
    @('shared\ControlsDock.cs', 'CONTROLS_DOCK_'),
    @('shared\ThemeSheet.cs', 'THEME_SHEET_'),
    @('shared\ToastIdentity.cs', 'TOAST_IDENTITY_'),
    @('shared\AudioGroup.cs', 'AUDIO_GROUP_'),
    @('shared\ObsLaunch.cs', 'OBS_LAUNCH_'),
    @('shared\ObsExit.cs', 'OBS_EXIT_'),
    @('shared\AudioEndpoints.cs', 'AUDIO_ENDPOINTS_'),
    @('shared\DesktopAudioExclusions.cs', 'DESKTOP_EXCLUSIONS_'),
    @('shared\OverlayScene.cs', 'OVERLAY_SCENE_'),
    @('shared\Encoder.cs', 'ENCODER_'),
    @('shared\LanguageMatch.cs', 'LANGUAGE_'),
    @('shared\SettingDefaults.cs', 'DEFAULT_'),
    @('shared\SettingLimits.cs', 'LIMIT_'),
    @('shared\HotkeyModifiers.cs', 'HOTKEY_MODIFIERS_'),
    @('shared\SleepOverrideRequest.cs', 'SLEEP_OVERRIDE_')
)
foreach ($pair in $rsModules) {
    foreach ($line in (Parse-CsConsts $pair[0] $pair[1])) {
        $rsLines.Add($line)
    }
}
$rsLines.Add("pub const HELPER_ORIGIN: &str = $(To-RustStr $origin);")
$rsLines.Add("pub const SUPPORTED_LOCALES: &[&str] = &[$(($localeCodes | ForEach-Object { To-RustStr $_ }) -join ', ')];")
$rsOldPlaces = ($oldPlaces.Keys | ForEach-Object {
    $list = @($oldPlaces[$_] | ForEach-Object { To-RustStr $_ })
    "    ($(To-RustStr $_), &[$($list -join ', ')]),"
}) -join "`n"
$rsLines.Add("pub const STATE_OLD_PLACES: &[(&str, &[&str])] = &[`n$rsOldPlaces`n];")
Write-Generated "helper_shared_values.rs" (($rsLines -join "`n") + "`n")

Write-Host "    ReplayKit helper $origin, saved state in $replaykitFolder\$stateFolder"
