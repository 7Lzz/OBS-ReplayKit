# writes the values shared/src/values.rs owns out for the native plugin, the share window, the process host, the controls dock and the bundle pack step. build.bat runs it before every build, and a file is only rewritten when its text changes so the plugin and share window builds can still tell they are up to date
$ErrorActionPreference = "Stop"

. (Join-Path $PSScriptRoot 'build_layout.ps1')
$repoRoot = Split-Path -Parent $PSScriptRoot
$valuesPath = Join-Path $repoRoot 'shared\src\values.rs'
if (-not (Test-Path -LiteralPath $valuesPath)) { throw "Missing shared values source: $valuesPath" }
$valuesText = Get-Content -LiteralPath $valuesPath -Raw

function Read-RustStr([string]$name, [string]$what) {
    $pattern = 'pub\s+const\s+' + [regex]::Escape($name) + '\s*:\s*&str\s*=\s*"((?:[^"\\]|\\.)*)"\s*;'
    $match = [regex]::Match($valuesText, $pattern)
    if (-not $match.Success) { throw "Could not read $what ($name) from $valuesPath" }
    return [regex]::Unescape($match.Groups[1].Value)
}

function Read-RustInt([string]$name, [string]$what) {
    $pattern = 'pub\s+const\s+' + [regex]::Escape($name) + '\s*:\s*i32\s*=\s*(-?\d+)\s*;'
    $match = [regex]::Match($valuesText, $pattern)
    if (-not $match.Success) { throw "Could not read $what ($name) from $valuesPath" }
    return [int]$match.Groups[1].Value
}

function Read-RustStrSlice([string]$name, [string]$what) {
    $pattern = 'pub\s+const\s+' + [regex]::Escape($name) + '\s*:\s*&\[&str\]\s*=\s*&\[([\s\S]*?)\]\s*;'
    $match = [regex]::Match($valuesText, $pattern)
    if (-not $match.Success) { throw "Could not read $what ($name) from $valuesPath" }
    $items = @([regex]::Matches($match.Groups[1].Value, '"((?:[^"\\]|\\.)*)"') | ForEach-Object { [regex]::Unescape($_.Groups[1].Value) })
    if ($items.Count -eq 0) { throw "$name in $valuesPath is empty" }
    return $items
}

$helperHost = Read-RustStr 'HELPER_ENDPOINT_HOST' 'the helper host'
$port = Read-RustInt 'HELPER_ENDPOINT_PORT' 'the helper port'
$replaykitFolder = Read-RustStr 'REPLAYKIT_FOLDER_NAME' 'the replaykit folder'
$helperExe = Read-RustStr 'REPLAYKIT_FOLDER_HELPER_EXE' 'the helper exe'
$stateFolder = Read-RustStr 'STATE_LAYOUT_FOLDER' 'the state folder'
$tempFolder = Read-RustStr 'TEMP_LAYOUT_FOLDER' 'the temp folder'
$tempScratch = Read-RustStr 'TEMP_LAYOUT_SCRATCH_FOLDER' 'the scratch folder'
$tempClipBuffer = Read-RustStr 'TEMP_LAYOUT_CLIP_BUFFER_FOLDER' 'the clip buffer folder'
$tempLogs = Read-RustStr 'TEMP_LAYOUT_LOGS_FOLDER' 'the logs folder'
$shareLog = Read-RustStr 'TEMP_LAYOUT_SHARE_WINDOW_LOG_FILE' 'the share window log'
if ($shareLog -notmatch '^[a-z0-9][a-z0-9._-]{0,63}$') { throw "Share window log must be one plain file name, got '$shareLog'" }

# the share window names, in a header of their own that the share window includes and shared_values.hpp includes for the plugin, since an update ends a running window whose exe changed and a change elsewhere in shared/ must not rebuild it
$shareMap = [ordered]@{
    ExeName           = 'SHARE_WINDOW_EXE_NAME'
    Folder            = 'SHARE_WINDOW_FOLDER'
    PipeName          = 'SHARE_WINDOW_PIPE_NAME'
    StateMappingName  = 'SHARE_WINDOW_STATE_MAPPING_NAME'
    FrameEventName    = 'SHARE_WINDOW_FRAME_EVENT_NAME'
    AudioEventName    = 'SHARE_WINDOW_AUDIO_EVENT_NAME'
    InstanceMutexName = 'SHARE_WINDOW_INSTANCE_MUTEX_NAME'
    WindowClass       = 'SHARE_WINDOW_WINDOW_CLASS'
}
$share = [ordered]@{}
foreach ($name in $shareMap.Keys) {
    $value = Read-RustStr $shareMap[$name] "the share window $name"
    if ($value -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$') { throw "Share window $name has an unexpected shape: '$value'" }
    $share[$name] = $value
}
$shareProtocol = Read-RustInt 'SHARE_WINDOW_PROTOCOL_VERSION' 'the share window protocol'
$programPreviewMapping = Read-RustStr 'PROGRAM_PREVIEW_MAPPING_NAME' 'the program preview mapping name'
$programPreviewBytes = Read-RustInt 'PROGRAM_PREVIEW_MAPPING_BYTES' 'the program preview mapping size'
$programPreviewHeader = Read-RustInt 'PROGRAM_PREVIEW_HEADER_BYTES' 'the program preview header size'
$programPreviewWidth = Read-RustInt 'PROGRAM_PREVIEW_WIDTH' 'the program preview width'
$programPreviewQuality = Read-RustInt 'PROGRAM_PREVIEW_JPEG_QUALITY' 'the program preview jpeg quality'

# the mixer grouping id, in a header of its own in the process host folder, since the host fingerprints only its own folder and must rebuild when the id changes
$audioGroup = [guid](Read-RustStr 'AUDIO_GROUP_OBS_SESSION_GROUP' 'the obs audio group')
$groupBytes = $audioGroup.ToByteArray()
$cppAudioGroup = '{{0x{0:x8}, 0x{1:x4}, 0x{2:x4}, {{{3}}}}}' -f [BitConverter]::ToUInt32($groupBytes, 0), [BitConverter]::ToUInt16($groupBytes, 4), [BitConverter]::ToUInt16($groupBytes, 6), (($groupBytes[8..15] | ForEach-Object { '0x{0:x2}' -f $_ }) -join ', ')
$cppShare = ($share.Keys | ForEach-Object { "inline constexpr wchar_t kShareWindow$_[] = L`"$($share[$_])`";" }) -join "`n"
$localeCodes = (Read-RustStr 'LANGUAGE_SUPPORTED_CODES' 'the supported languages') -split ','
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
$roleHostStopped = Read-RustStr 'STATE_LAYOUT_ROLE_HOST_STOPPED_FILE' 'the role host stop file'
if ($roleHostStopped -notmatch '^[a-z0-9][a-z0-9._-]{0,63}$') { throw "Role host stop file must be one plain file name, got '$roleHostStopped'" }
$obsArgs = Read-RustStr 'OBS_LAUNCH_ARGUMENTS' 'the obs launch arguments'
if ($obsArgs -notmatch '^(--[a-z0-9-]+(=[A-Za-z0-9-]+)?)( --[a-z0-9-]+(=[A-Za-z0-9=-]+)?)*$') { throw "OBS launch arguments must be plain switches, got '$obsArgs'" }
foreach ($name in $tempFolder, $tempScratch, $tempClipBuffer) { if ($name -notmatch '^[A-Za-z0-9][A-Za-z0-9-]{0,31}$') { throw "Temp folder must be one plain folder name, got '$name'" } }
$origin = "http://${helperHost}:$port"

# the game out of focus card, whose source the plugin registers and adds to the scenes and the capture switch shows
$focusCardName = Read-RustStr 'OVERLAY_SCENE_FOCUS_CARD_SOURCE_NAME' 'the focus card source name'
$sceneModuleKey = Read-RustStr 'OVERLAY_SCENE_SCENE_MODULE_KEY' 'the scene module key'
$uploadHotkeyKey = Read-RustStr 'OVERLAY_SCENE_UPLOAD_HOTKEY_KEY' 'the upload hotkey key'
$focusCardKind = Read-RustStr 'OVERLAY_SCENE_FOCUS_CARD_SOURCE_KIND' 'the focus card source kind'
if ($focusCardName -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$') { throw "Focus card source name has an unexpected shape: '$focusCardName'" }
if ($focusCardKind -notmatch '^[a-z0-9][a-z0-9_-]{0,63}$') { throw "Focus card source kind has an unexpected shape: '$focusCardKind'" }

# the three captures the capture switch of the plugin shows one at a time and the focus card covers
$captures = [ordered]@{
    Display = Read-RustStr 'OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME' 'the Display capture source name'
    Game    = Read-RustStr 'OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME' 'the Game capture source name'
    Window  = Read-RustStr 'OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME' 'the Window capture source name'
}
foreach ($kind in $captures.Keys) {
    if ($captures[$kind] -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$') { throw "$kind capture source name has an unexpected shape: '$($captures[$kind])'" }
}

# the three audio sources of the scene collection whose monitoring and program lists the plugin keeps
$audioSources = [ordered]@{
    Mic          = Read-RustStr 'OVERLAY_SCENE_MIC_SOURCE_NAME' 'the Mic source name'
    DesktopAudio = Read-RustStr 'OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME' 'the DesktopAudio source name'
    DiscordAudio = Read-RustStr 'OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME' 'the DiscordAudio source name'
}
foreach ($kind in $audioSources.Keys) {
    if ($audioSources[$kind] -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._()-]{0,63}$') { throw "$kind source name has an unexpected shape: '$($audioSources[$kind])'" }
}

# every discord build, which the plugin keeps in the program lists of the desktop and discord audio sources
$discordPrograms = Read-RustStrSlice 'DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS' 'the discord programs'
foreach ($program in $discordPrograms) { if ($program -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}\.exe$') { throw "Discord program has an unexpected shape: '$program'" } }
$cppDiscordPrograms = ($discordPrograms | ForEach-Object { '"' + $_ + '"' }) -join ', '

# the input overlay sources the plugin groups and hides together, their group, and the source kind of the bongo cat it registers
$overlayNames = [ordered]@{
    WasdSourceName        = Read-RustStr 'OVERLAY_SCENE_WASD_SOURCE_NAME' 'the WasdSourceName'
    MouseSourceName       = Read-RustStr 'OVERLAY_SCENE_MOUSE_SOURCE_NAME' 'the MouseSourceName'
    InputOverlayGroupName = Read-RustStr 'OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME' 'the InputOverlayGroupName'
    BongoSourceKind       = Read-RustStr 'OVERLAY_SCENE_BONGO_SOURCE_KIND' 'the BongoSourceKind'
    LegacyBongoSourceKind = Read-RustStr 'OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND' 'the LegacyBongoSourceKind'
    InputOverlaySourceKind = Read-RustStr 'OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND' 'the InputOverlaySourceKind'
}
foreach ($name in $overlayNames.Keys) {
    if ($overlayNames[$name] -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$') { throw "$name has an unexpected shape: '$($overlayNames[$name])'" }
}

# the windows the plugin makes beside obs, with the titles the helper finds them by and their smallest sizes
$windows = [ordered]@{}
foreach ($name in 'Settings', 'Clips', 'Setup') {
    $upper = $name.ToUpperInvariant()
    $title = Read-RustStr "WINDOW_LAYOUT_${upper}_TITLE" "the $name window title"
    if ($title -notmatch '^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$') { throw "$name window title has an unexpected shape: '$title'" }
    $width = Read-RustInt "WINDOW_LAYOUT_${upper}_MIN_WIDTH" "the $name window width"
    $height = Read-RustInt "WINDOW_LAYOUT_${upper}_MIN_HEIGHT" "the $name window height"
    if ($width -lt 200 -or $height -lt 200) { throw "$name window minimum size is too small: ${width}x$height" }
    $windows[$name] = @{ Title = $title; Width = $width; Height = $height }
}

# the pipe the plugin serves for the helper, and the longest line it takes
$ipcPipe = Read-RustStr 'IPC_PIPE_NAME' 'the ipc pipe name'
if ($ipcPipe -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$') { throw "IPC pipe name has an unexpected shape: '$ipcPipe'" }
$ipcLineBytes = Read-RustInt 'IPC_PIPE_MAX_LINE_BYTES' 'the ipc line limit'
if ($ipcLineBytes -lt 1024 -or $ipcLineBytes -gt 1048576) { throw "IPC line limit is out of range: $ipcLineBytes" }

# the video encoders obs registers, which the plugin falls back to when the profile names one that did not load
$encoderMap = [ordered]@{
    NvencH264 = 'ENCODER_NVENC_H264'
    NvencHevc = 'ENCODER_NVENC_HEVC'
    AmfH264   = 'ENCODER_AMF_H264'
    AmfHevc   = 'ENCODER_AMF_HEVC'
    QsvH264   = 'ENCODER_QSV_H264'
    QsvHevc   = 'ENCODER_QSV_HEVC'
    X264      = 'ENCODER_X264'
}
$encoders = [ordered]@{}
foreach ($name in $encoderMap.Keys) {
    $value = Read-RustStr $encoderMap[$name] "the $name encoder id"
    if ($value -notmatch '^[a-z0-9_]{1,63}$') { throw "Encoder id $name has an unexpected shape: '$value'" }
    $encoders[$name] = $value
}
$cppEncoders = ($encoders.Keys | ForEach-Object { "inline constexpr char kEncoder$_[] = `"$($encoders[$_])`";" }) -join "`n"

# the settings file the plugin reads before the helper is up, and the card the plugin draws for the share window with what the card may hold
$settingsFile = Read-RustStr 'STATE_LAYOUT_SETTINGS_FILE' 'the settings file'
$helperConfigFile = Read-RustStr 'STATE_LAYOUT_HELPER_CONFIG_FILE' 'the helper config file'
$shareCardFile = Read-RustStr 'STATE_LAYOUT_SHARE_COVER_CARD_FILE' 'the share card file'
$profilePictureFile = Read-RustStr 'STATE_LAYOUT_PROFILE_PICTURE_FILE' 'the profile picture file'
$windowStateFile = Read-RustStr 'STATE_LAYOUT_WINDOW_STATE_FILE' 'the window state file'
foreach ($name in $settingsFile, $shareCardFile, $profilePictureFile, $windowStateFile) { if ($name -notmatch '^[a-z0-9][a-z0-9._-]{0,63}$') { throw "State file must be one plain file name, got '$name'" } }

# the browser dock of the controls page, which the plugin finds and keeps titled, and the repository the obs settings column links to
$controlsDock = [ordered]@{
    Uuid        = Read-RustStr 'CONTROLS_DOCK_UUID' 'the controls dock Uuid'
    Title       = Read-RustStr 'CONTROLS_DOCK_TITLE' 'the controls dock Title'
    LegacyTitle = Read-RustStr 'CONTROLS_DOCK_LEGACY_TITLE' 'the controls dock LegacyTitle'
}
if ($controlsDock['Uuid'] -notmatch '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$') { throw "Controls dock uuid has an unexpected shape: '$($controlsDock['Uuid'])'" }
foreach ($name in 'Title', 'LegacyTitle') { if ($controlsDock[$name] -notmatch '^[A-Za-z][A-Za-z ]{0,63}$') { throw "Controls dock $name has an unexpected shape: '$($controlsDock[$name])'" } }

$repoOwner = Read-RustStr 'REPLAYKIT_REPO_OWNER' 'the repository owner'
$repoName = Read-RustStr 'REPLAYKIT_REPO_NAME' 'the repository name'
foreach ($name in $repoOwner, $repoName) { if ($name -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$') { throw "Repository part has an unexpected shape: '$name'" } }
$shareCardText = Read-RustInt 'LIMIT_SHARE_COVER_TEXT_MAX_LENGTH' 'the share card text length'
if ($shareCardText -lt 1 -or $shareCardText -gt 1000) { throw "Share card text length is out of range: $shareCardText" }
$shareBackgrounds = Read-RustStrSlice 'LIMIT_SHARE_COVER_BACKGROUNDS' 'the share card backgrounds'
foreach ($value in $shareBackgrounds) { if ($value -notmatch '^[a-z]{1,31}$') { throw "Share card background has an unexpected shape: '$value'" } }
$cppBackgrounds = ($shareBackgrounds | ForEach-Object { '"' + $_ + '"' }) -join ', '

# the app id the plugin gives the obs process, the one the helper shows its clip notifications under
$toastAppId = Read-RustStr 'TOAST_IDENTITY_APP_ID' 'the toast app id'
if ($toastAppId -notmatch '^[A-Za-z0-9][A-Za-z0-9.]{0,127}$') { throw "Toast app id has an unexpected shape: '$toastAppId'" }
$cppWindows = ($windows.Keys | ForEach-Object { "inline constexpr char k${_}WindowTitle[] = `"$($windows[$_].Title)`";`ninline constexpr int k${_}WindowMinWidth = $($windows[$_].Width);`ninline constexpr int k${_}WindowMinHeight = $($windows[$_].Height);" }) -join "`n"

# the old places of each state file, from STATE_OLD_PLACES in shared/src/values.rs, so the plugin looks where the helper and the installer look
$oldPlacesMatch = [regex]::Match($valuesText, 'pub\s+const\s+STATE_OLD_PLACES\s*:\s*&\[\(&str,\s*&\[&str\]\)\]\s*=\s*&\[([\s\S]*?)\];')
if (-not $oldPlacesMatch.Success) { throw "Could not read STATE_OLD_PLACES from $valuesPath" }
$oldPlaces = [ordered]@{}
foreach ($m in [regex]::Matches($oldPlacesMatch.Groups[1].Value, '\("([^"]+)"\s*,\s*&\[([^\]]*)\]\)')) {
    $file = $m.Groups[1].Value
    if ($file -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]*$') { throw "STATE_OLD_PLACES entry has no plain file name: '$file'" }
    $places = @([regex]::Matches($m.Groups[2].Value, '"([^"]*)"') | ForEach-Object { $_.Groups[1].Value })
    if ($places.Count -lt 1 -or $places.Count -gt 3) { throw "STATE_OLD_PLACES entry $file needs one to three old folders" }
    foreach ($p in $places) {
        if ($p -ne '' -and $p -notmatch '^[a-z0-9][a-z0-9-]*(/[a-z0-9][a-z0-9-]*)*/$') { throw "STATE_OLD_PLACES old folder has an unexpected shape: '$p'" }
    }
    $oldPlaces[$file] = $places
}
if ($oldPlaces.Count -lt 1) { throw 'Could not read the entries of STATE_OLD_PLACES' }
$cppPlaces = ($oldPlaces.Keys | ForEach-Object { $list = @($oldPlaces[$_] | ForEach-Object { '"' + $_ + '"' }); while ($list.Count -lt 3) { $list += 'nullptr' }; "`t{`"" + $_ + '", {' + ($list -join ', ') + '}},' }) -join "`n"

function Write-Generated([string]$relativePath, [string]$text) {
    $path = Join-Path $ReplayKitGenerated $relativePath
    Assert-BuildPath $path
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $path) | Out-Null
    if ((Test-Path -LiteralPath $path) -and ([IO.File]::ReadAllText($path) -ceq $text)) { return }
    [IO.File]::WriteAllText($path, $text, [Text.UTF8Encoding]::new($false))
}

Write-Generated "share_window_values.hpp" @"
// generated by scripts/sync_shared.ps1 from shared/src/values.rs -- edit that file, not this one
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
// generated by scripts/sync_shared.ps1 from shared/src/values.rs -- edit that file, not this one
#pragma once

#include <guiddef.h>

inline constexpr GUID kObsAudioGroup = $cppAudioGroup;

"@

Write-Generated "replaykit_folder.hpp" @"
// generated by scripts/sync_shared.ps1 from shared/src/values.rs -- edit that file, not this one
#pragma once

inline constexpr wchar_t kReplayKitFolder[] = L"$replaykitFolder";
inline constexpr wchar_t kHelperExe[] = L"$cppHelperExe";
inline constexpr wchar_t kStateFolder[] = L"$stateFolder";
inline constexpr wchar_t kRoleHostStoppedFile[] = L"$roleHostStopped";

"@

Write-Generated "core\shared_values.hpp" @"
// generated by scripts/sync_shared.ps1 from shared/src/values.rs, with the share window names from share_window_values.hpp -- edit shared/src/values.rs, not this one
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
// generated by scripts/sync_shared.ps1 from shared/src/values.rs -- edit that file, not this one
window.RK_HELPER_ORIGIN = "$origin";

"@

# the plugin zips of the release bundle, for the pack script; the installer reads the same constants from shared/src/values.rs
$bundleMap = [ordered]@{
    BangoCatZip            = 'BUNDLE_BANGO_CAT_ZIP'
    BangoCatZipRoot        = 'BUNDLE_BANGO_CAT_ZIP_ROOT'
    BangoCatPluginDir      = 'BUNDLE_BANGO_CAT_PLUGIN_DIR'
    PresetsZip             = 'BUNDLE_PRESETS_ZIP'
    PresetsZipRoot         = 'BUNDLE_PRESETS_ZIP_ROOT'
    InputOverlayZip        = 'BUNDLE_INPUT_OVERLAY_ZIP'
    InputOverlayZipRoot    = 'BUNDLE_INPUT_OVERLAY_ZIP_ROOT'
    WinCaptureAudioZip     = 'BUNDLE_WIN_CAPTURE_AUDIO_ZIP'
    WinCaptureAudioDllDir  = 'BUNDLE_WIN_CAPTURE_AUDIO_DLL_DIR'
    WinCaptureAudioDll     = 'BUNDLE_WIN_CAPTURE_AUDIO_DLL'
    WinCaptureAudioDataDir = 'BUNDLE_WIN_CAPTURE_AUDIO_DATA_DIR'
    InstallersZip          = 'BUNDLE_INSTALLERS_ZIP'
    VbCablePack            = 'BUNDLE_VB_CABLE_PACK'
    ShaderfilterZip        = 'BUNDLE_SHADERFILTER_ZIP'
}
$bundle = [ordered]@{}
foreach ($name in $bundleMap.Keys) {
    $value = Read-RustStr $bundleMap[$name] "the bundle name $name"
    $shape = if ($name -like '*Zip' -or $name -eq 'VbCablePack') { '^[A-Za-z0-9][A-Za-z0-9 ._-]*\.zip$' } elseif ($name -like '*Dll') { '^[A-Za-z0-9][A-Za-z0-9._-]*\.dll$' } else { '^([A-Za-z0-9][A-Za-z0-9 ._-]*/)+$' }
    if ($value -notmatch $shape -or $value -match '(^|/)\.\.?/') { throw "Bundle name $name has an unexpected shape: '$value'" }
    $bundle[$name] = $value.Replace('/', '\')
}
$bundle['BangoCatZipPrefix'] = $bundle['BangoCatZipRoot'] + $bundle['BangoCatPluginDir']
$bundle['ReplayKitFolder'] = $replaykitFolder
Write-Generated "bundle_layout.json" (($bundle | ConvertTo-Json) + "`n")

Write-Host "    ReplayKit helper $origin, saved state in $replaykitFolder\$stateFolder"
