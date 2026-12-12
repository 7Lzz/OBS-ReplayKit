// writes the values shared/src/values.rs owns out for the native plugin, the share window, the process host and the controls dock; a file is only rewritten when its text changes so the native builds can still tell they are up to date

use regex::Regex;
use replaykit_shared::values as v;

use crate::layout::{BuildLayout, write_if_changed};

fn check_re(value: &str, pattern: &str, what: &str) -> Result<(), String> {
    let re = Regex::new(pattern).unwrap();
    if !re.is_match(value) {
        return Err(format!("{what} has an unexpected shape: '{value}'"));
    }
    Ok(())
}

fn format_cpp_guid(guid_str: &str) -> Result<String, String> {
    let parts: Vec<&str> = guid_str.split('-').collect();
    if parts.len() != 5
        || parts[0].len() != 8
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 4
        || parts[4].len() != 12
    {
        return Err(format!("Invalid GUID '{guid_str}'"));
    }
    let d1 = u32::from_str_radix(parts[0], 16).map_err(|_| format!("Invalid GUID '{guid_str}'"))?;
    let d2 = u16::from_str_radix(parts[1], 16).map_err(|_| format!("Invalid GUID '{guid_str}'"))?;
    let d3 = u16::from_str_radix(parts[2], 16).map_err(|_| format!("Invalid GUID '{guid_str}'"))?;
    let tail = format!("{}{}", parts[3], parts[4]);
    let mut d4 = Vec::with_capacity(8);
    for i in 0..8 {
        let byte = u8::from_str_radix(&tail[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("Invalid GUID '{guid_str}'"))?;
        d4.push(format!("0x{byte:02x}"));
    }
    Ok(format!(
        "{{0x{d1:08x}, 0x{d2:04x}, 0x{d3:04x}, {{{}}}}}",
        d4.join(", ")
    ))
}

pub fn run(layout: &BuildLayout) -> Result<(), String> {
    let helper_host = v::HELPER_ENDPOINT_HOST;
    let port = v::HELPER_ENDPOINT_PORT;
    let helper_port_file = v::TEMP_LAYOUT_HELPER_PORT_FILE;
    check_re(helper_port_file, r"^[a-z0-9][a-z0-9._-]{0,63}$", "Helper port file")?;
    let replaykit_folder = v::REPLAYKIT_FOLDER_NAME;
    let helper_exe = v::REPLAYKIT_FOLDER_HELPER_EXE;
    let state_folder = v::STATE_LAYOUT_FOLDER;
    let temp_folder = v::TEMP_LAYOUT_FOLDER;
    let temp_scratch = v::TEMP_LAYOUT_SCRATCH_FOLDER;
    let temp_clip_buffer = v::TEMP_LAYOUT_CLIP_BUFFER_FOLDER;
    let temp_logs = v::TEMP_LAYOUT_LOGS_FOLDER;
    let share_log = v::TEMP_LAYOUT_SHARE_WINDOW_LOG_FILE;

    check_re(share_log, r"^[a-z0-9][a-z0-9._-]{0,63}$", "Share window log")?;

    let share_fields = [
        ("ExeName", v::SHARE_WINDOW_EXE_NAME),
        ("Folder", v::SHARE_WINDOW_FOLDER),
        ("PipeName", v::SHARE_WINDOW_PIPE_NAME),
        ("StateMappingName", v::SHARE_WINDOW_STATE_MAPPING_NAME),
        ("FrameEventName", v::SHARE_WINDOW_FRAME_EVENT_NAME),
        ("AudioEventName", v::SHARE_WINDOW_AUDIO_EVENT_NAME),
        ("InstanceMutexName", v::SHARE_WINDOW_INSTANCE_MUTEX_NAME),
        ("WindowClass", v::SHARE_WINDOW_WINDOW_CLASS),
    ];
    for (name, val) in share_fields {
        check_re(val, r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$", &format!("Share window {name}"))?;
    }
    let cpp_share = share_fields
        .iter()
        .map(|(name, val)| format!("inline constexpr wchar_t kShareWindow{name}[] = L\"{val}\";"))
        .collect::<Vec<_>>()
        .join("\n");

    let cpp_audio_group = format_cpp_guid(v::AUDIO_GROUP_OBS_SESSION_GROUP)?;

    let locale_codes: Vec<&str> = v::LANGUAGE_SUPPORTED_CODES.split(',').collect();
    for code in &locale_codes {
        check_re(code, r"^[a-z]{2,3}-[A-Za-z]{2,4}$", "Locale code")?;
    }
    let cpp_locales = locale_codes
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");

    // every consumer pastes these into code or into a path, so anything outside the expected shape is refused
    check_re(helper_host, r"^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$", "Helper host")?;
    if !(1024..=65535).contains(&port) {
        return Err(format!("Helper port must be between 1024 and 65535, got {port}"));
    }
    check_re(replaykit_folder, r"^[A-Za-z0-9][A-Za-z0-9._-]{0,31}$", "ReplayKit folder")?;
    check_re(
        helper_exe,
        r"^([A-Za-z0-9][A-Za-z0-9._-]*\\)+[A-Za-z0-9][A-Za-z0-9._-]*\.exe$",
        "Helper exe",
    )?;
    let cpp_helper_exe = helper_exe.replace('\\', "\\\\");
    check_re(state_folder, r"^[a-z0-9][a-z0-9-]{0,31}$", "State folder")?;
    let role_host_stopped = v::STATE_LAYOUT_ROLE_HOST_STOPPED_FILE;
    check_re(role_host_stopped, r"^[a-z0-9][a-z0-9._-]{0,63}$", "Role host stop file")?;
    let obs_args = v::OBS_LAUNCH_ARGUMENTS;
    check_re(
        obs_args,
        r"^(--[a-z0-9-]+(=[A-Za-z0-9-]+)?)( --[a-z0-9-]+(=[A-Za-z0-9=-]+)?)*$",
        "OBS launch arguments",
    )?;
    for name in [temp_folder, temp_scratch, temp_clip_buffer] {
        check_re(name, r"^[A-Za-z0-9][A-Za-z0-9-]{0,31}$", "Temp folder")?;
    }
    let origin = format!("http://{helper_host}:{port}");

    check_re(
        v::OVERLAY_SCENE_FOCUS_CARD_SOURCE_NAME,
        r"^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$",
        "Focus card source name",
    )?;
    check_re(
        v::OVERLAY_SCENE_FOCUS_CARD_SOURCE_KIND,
        r"^[a-z0-9][a-z0-9_-]{0,63}$",
        "Focus card source kind",
    )?;

    for (kind, name) in [
        ("Display", v::OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME),
        ("Game", v::OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME),
        ("Window", v::OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME),
    ] {
        check_re(name, r"^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$", &format!("{kind} capture source name"))?;
    }

    for (kind, name) in [
        ("Mic", v::OVERLAY_SCENE_MIC_SOURCE_NAME),
        ("DesktopAudio", v::OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME),
        ("DiscordAudio", v::OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME),
    ] {
        check_re(name, r"^[A-Za-z0-9][A-Za-z0-9 ._()-]{0,63}$", &format!("{kind} source name"))?;
    }

    for prog in v::DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS {
        check_re(prog, r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}\.exe$", "Discord program")?;
    }
    let cpp_discord_programs = v::DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS
        .iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(", ");

    for prog in v::BLOCKED_GAME_WINDOW_EXES {
        check_re(prog, r"^[a-z0-9][a-z0-9._-]{0,63}\.exe$", "Blocked game exe")?;
    }
    let cpp_blocked_game_exes = v::BLOCKED_GAME_WINDOW_EXES
        .iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(", ");
    check_re(v::OVERLAY_SCENE_WANTED_MONITOR_KEY, r"^[a-z0-9_]{1,63}$", "Wanted monitor key")?;
    check_re(v::OBS_EXIT_ROLE_HOST_FOLDER, r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$", "Role host folder")?;
    check_re(v::ROLE_HOST_EXE_NAME, r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}\.exe$", "Role host exe")?;
    check_re(v::ROLE_HOST_VERSION_EXPORT, r"^[A-Za-z_][A-Za-z0-9_]{0,63}$", "Role host export")?;
    check_re(v::ROLE_HOST_HELPER_ARG, r"^--[a-z0-9-]{1,63}$", "Role host helper arg")?;

    for (label, val) in [
        ("WasdSourceName", v::OVERLAY_SCENE_WASD_SOURCE_NAME),
        ("MouseSourceName", v::OVERLAY_SCENE_MOUSE_SOURCE_NAME),
        ("InputOverlayGroupName", v::OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME),
        ("BongoSourceKind", v::OVERLAY_SCENE_BONGO_SOURCE_KIND),
        ("LegacyBongoSourceKind", v::OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND),
        ("InputOverlaySourceKind", v::OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND),
    ] {
        check_re(val, r"^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$", label)?;
    }

    let windows = [
        ("Settings", v::WINDOW_LAYOUT_SETTINGS_TITLE, v::WINDOW_LAYOUT_SETTINGS_MIN_WIDTH, v::WINDOW_LAYOUT_SETTINGS_MIN_HEIGHT),
        ("Clips", v::WINDOW_LAYOUT_CLIPS_TITLE, v::WINDOW_LAYOUT_CLIPS_MIN_WIDTH, v::WINDOW_LAYOUT_CLIPS_MIN_HEIGHT),
        ("Setup", v::WINDOW_LAYOUT_SETUP_TITLE, v::WINDOW_LAYOUT_SETUP_MIN_WIDTH, v::WINDOW_LAYOUT_SETUP_MIN_HEIGHT),
    ];
    let mut cpp_windows_lines = Vec::new();
    for (name, title, w, h) in windows {
        check_re(title, r"^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$", &format!("{name} window title"))?;
        if w < 200 || h < 200 {
            return Err(format!("{name} window minimum size is too small: {w}x{h}"));
        }
        cpp_windows_lines.push(format!(
            "inline constexpr char k{name}WindowTitle[] = \"{title}\";\ninline constexpr int k{name}WindowMinWidth = {w};\ninline constexpr int k{name}WindowMinHeight = {h};"
        ));
    }
    let cpp_windows = cpp_windows_lines.join("\n");

    check_re(v::IPC_PIPE_NAME, r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$", "IPC pipe name")?;
    if !(1024..=1_048_576).contains(&v::IPC_PIPE_MAX_LINE_BYTES) {
        return Err(format!("IPC line limit is out of range: {}", v::IPC_PIPE_MAX_LINE_BYTES));
    }

    let encoders = [
        ("NvencH264", v::ENCODER_NVENC_H264),
        ("NvencHevc", v::ENCODER_NVENC_HEVC),
        ("AmfH264", v::ENCODER_AMF_H264),
        ("AmfHevc", v::ENCODER_AMF_HEVC),
        ("QsvH264", v::ENCODER_QSV_H264),
        ("QsvHevc", v::ENCODER_QSV_HEVC),
        ("X264", v::ENCODER_X264),
    ];
    for (name, val) in encoders {
        check_re(val, r"^[a-z0-9_]{1,63}$", &format!("Encoder id {name}"))?;
    }
    let cpp_encoders = encoders
        .iter()
        .map(|(name, val)| format!("inline constexpr char kEncoder{name}[] = \"{val}\";"))
        .collect::<Vec<_>>()
        .join("\n");

    for name in [
        v::STATE_LAYOUT_SETTINGS_FILE,
        v::STATE_LAYOUT_SHARE_COVER_CARD_FILE,
        v::STATE_LAYOUT_PROFILE_PICTURE_FILE,
        v::STATE_LAYOUT_WINDOW_STATE_FILE,
    ] {
        check_re(name, r"^[a-z0-9][a-z0-9._-]{0,63}$", "State file")?;
    }

    check_re(
        v::CONTROLS_DOCK_UUID,
        r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
        "Controls dock uuid",
    )?;
    check_re(v::CONTROLS_DOCK_TITLE, r"^[A-Za-z][A-Za-z ]{0,63}$", "Controls dock Title")?;
    check_re(v::CONTROLS_DOCK_LEGACY_TITLE, r"^[A-Za-z][A-Za-z ]{0,63}$", "Controls dock LegacyTitle")?;
    check_re(v::CONTROLS_DOCK_PAGE_PATH, r"^/[a-z0-9_-]{1,63}\.html$", "Controls dock PagePath")?;

    check_re(v::REPLAYKIT_REPO_OWNER, r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$", "Repository owner")?;
    check_re(v::REPLAYKIT_REPO_NAME, r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$", "Repository name")?;
    if !(1..=1000).contains(&v::LIMIT_SHARE_COVER_TEXT_MAX_LENGTH) {
        return Err(format!(
            "Share card text length is out of range: {}",
            v::LIMIT_SHARE_COVER_TEXT_MAX_LENGTH
        ));
    }
    for bg in v::LIMIT_SHARE_COVER_BACKGROUNDS {
        check_re(bg, r"^[a-z]{1,31}$", "Share card background")?;
    }
    let cpp_backgrounds = v::LIMIT_SHARE_COVER_BACKGROUNDS
        .iter()
        .map(|b| format!("\"{b}\""))
        .collect::<Vec<_>>()
        .join(", ");

    check_re(v::TOAST_IDENTITY_APP_ID, r"^[A-Za-z0-9][A-Za-z0-9.]{0,127}$", "Toast app id")?;

    if v::STATE_OLD_PLACES.is_empty() {
        return Err("STATE_OLD_PLACES is empty".to_string());
    }
    let mut cpp_places_lines = Vec::new();
    for &(file, places) in v::STATE_OLD_PLACES {
        check_re(file, r"^[A-Za-z0-9][A-Za-z0-9._-]*$", "STATE_OLD_PLACES file")?;
        if places.is_empty() || places.len() > 3 {
            return Err(format!("STATE_OLD_PLACES entry {file} needs one to three old folders"));
        }
        let mut items = Vec::with_capacity(3);
        for &p in places {
            if !p.is_empty() {
                check_re(p, r"^[a-z0-9][a-z0-9-]*(/[a-z0-9][a-z0-9-]*)*/$", "STATE_OLD_PLACES old folder")?;
            }
            items.push(format!("\"{p}\""));
        }
        while items.len() < 3 {
            items.push("nullptr".to_string());
        }
        cpp_places_lines.push(format!("\t{{\"{file}\", {{{}}}}},", items.join(", ")));
    }
    let cpp_places = cpp_places_lines.join("\n");

    // validate bundle names too so pack_bundle can trust them unconditionally
    let zip_re = r"^[A-Za-z0-9][A-Za-z0-9 ._-]*\.zip$";
    let dll_re = r"^[A-Za-z0-9][A-Za-z0-9._-]*\.dll$";
    let dir_re = r"^([A-Za-z0-9][A-Za-z0-9 ._-]*/)+$";
    for (name, val, pat) in [
        ("BangoCatZip", v::BUNDLE_BANGO_CAT_ZIP, zip_re),
        ("BangoCatZipRoot", v::BUNDLE_BANGO_CAT_ZIP_ROOT, dir_re),
        ("BangoCatPluginDir", v::BUNDLE_BANGO_CAT_PLUGIN_DIR, dir_re),
        ("PresetsZip", v::BUNDLE_PRESETS_ZIP, zip_re),
        ("PresetsZipRoot", v::BUNDLE_PRESETS_ZIP_ROOT, dir_re),
        ("InputOverlayZip", v::BUNDLE_INPUT_OVERLAY_ZIP, zip_re),
        ("InputOverlayZipRoot", v::BUNDLE_INPUT_OVERLAY_ZIP_ROOT, dir_re),
        ("WinCaptureAudioZip", v::BUNDLE_WIN_CAPTURE_AUDIO_ZIP, zip_re),
        ("WinCaptureAudioDllDir", v::BUNDLE_WIN_CAPTURE_AUDIO_DLL_DIR, dir_re),
        ("WinCaptureAudioDll", v::BUNDLE_WIN_CAPTURE_AUDIO_DLL, dll_re),
        ("WinCaptureAudioDataDir", v::BUNDLE_WIN_CAPTURE_AUDIO_DATA_DIR, dir_re),
        ("InstallersZip", v::BUNDLE_INSTALLERS_ZIP, zip_re),
        ("VbCablePack", v::BUNDLE_VB_CABLE_PACK, zip_re),
        ("ShaderfilterZip", v::BUNDLE_SHADERFILTER_ZIP, zip_re),
    ] {
        check_re(val, pat, &format!("Bundle name {name}"))?;
        if val.contains("/../") || val.starts_with("../") || val.contains("/./") || val.starts_with("./") {
            return Err(format!("Bundle name {name} has an unexpected shape: '{val}'"));
        }
    }

    let share_window_hpp = format!(
        "// generated by xtask sync-shared from shared/src/values.rs -- edit that file, not this one\n\
#pragma once\n\
\n\
namespace rk {{\n\
\n\
inline constexpr char kTempFolder[] = \"{temp_folder}\";\n\
inline constexpr char kTempLogsFolder[] = \"{temp_logs}\";\n\
inline constexpr wchar_t kShareWindowLogFile[] = L\"{share_log}\";\n\
{cpp_share}\n\
inline constexpr unsigned kShareWindowProtocolVersion = {proto};\n\
\n\
}} // namespace rk\n\
\n",
        proto = v::SHARE_WINDOW_PROTOCOL_VERSION,
    );
    write_if_changed(&layout.generated.join("share_window_values.hpp"), &share_window_hpp)?;

    let obs_audio_group_hpp = format!(
        "// generated by xtask sync-shared from shared/src/values.rs -- edit that file, not this one\n\
#pragma once\n\
\n\
#include <guiddef.h>\n\
\n\
inline constexpr GUID kObsAudioGroup = {cpp_audio_group};\n\
\n"
    );
    write_if_changed(&layout.generated.join("obs_audio_group.hpp"), &obs_audio_group_hpp)?;

    let replaykit_folder_hpp = format!(
        "// generated by xtask sync-shared from shared/src/values.rs -- edit that file, not this one\n\
#pragma once\n\
\n\
inline constexpr wchar_t kReplayKitFolder[] = L\"{replaykit_folder}\";\n\
inline constexpr wchar_t kHelperExe[] = L\"{cpp_helper_exe}\";\n\
inline constexpr wchar_t kStateFolder[] = L\"{state_folder}\";\n\
inline constexpr wchar_t kRoleHostStoppedFile[] = L\"{role_host_stopped}\";\n\
\n"
    );
    write_if_changed(&layout.generated.join("replaykit_folder.hpp"), &replaykit_folder_hpp)?;

    let shared_values_hpp = format!(
        "// generated by xtask sync-shared from shared/src/values.rs, with the share window names from share_window_values.hpp -- edit shared/src/values.rs, not this one\n\
#pragma once\n\
\n\
#include \"share_window_values.hpp\"\n\
\n\
namespace rk {{\n\
\n\
inline constexpr char kHelperHost[] = \"{helper_host}\";\n\
inline constexpr int kHelperPort = {port};\n\
inline constexpr char kTempHelperPortFile[] = \"{helper_port_file}\";\n\
inline constexpr wchar_t kIpcPipeName[] = L\"\\\\\\\\.\\\\pipe\\\\{ipc_pipe}\";\n\
inline constexpr int kIpcMaxLineBytes = {ipc_line_bytes};\n\
inline constexpr int kSettingsFileMaxBytes = {settings_max_bytes};\n\
inline constexpr int kDefaultReplaySeconds = {default_replay_secs};\n\
inline constexpr int kReplaySecondsMin = {replay_secs_min};\n\
inline constexpr int kReplaySecondsMax = {replay_secs_max};\n\
inline constexpr int kScreenshareSwitchDelayDefaultMs = {switch_delay_default_ms};\n\
inline constexpr int kScreenshareSwitchDelayMinMs = {switch_delay_min_ms};\n\
inline constexpr int kScreenshareSwitchDelayMaxMs = {switch_delay_max_ms};\n\
inline constexpr int kScreenshareGameOverridesMax = {game_overrides_max};\n\
inline constexpr const char *kBlockedGameWindowExes[] = {{{cpp_blocked_game_exes}}};\n\
inline constexpr char kWantedMonitorKey[] = \"{wanted_monitor_key}\";\n\
inline constexpr char kRoleHostFolder[] = \"{role_host_folder}\";\n\
inline constexpr char kRoleHostExeName[] = \"{role_host_exe}\";\n\
inline constexpr char kRoleHostVersionExport[] = \"{role_host_export}\";\n\
inline constexpr char kRoleHostHelperArg[] = \"{role_host_arg}\";\n\
inline constexpr char kSettingsFile[] = \"{settings_file}\";\n\
inline constexpr char kHelperConfigFile[] = \"{helper_config_file}\";\n\
inline constexpr char kShareCoverCardFile[] = \"{share_card_file}\";\n\
inline constexpr char kProfilePictureFile[] = \"{profile_pic_file}\";\n\
inline constexpr char kWindowStateFile[] = \"{window_state_file}\";\n\
inline constexpr char kControlsDockUuid[] = \"{dock_uuid}\";\n\
inline constexpr char kControlsDockTitle[] = \"{dock_title}\";\n\
inline constexpr char kControlsDockLegacyTitle[] = \"{dock_legacy}\";\n\
inline constexpr char kControlsDockPagePath[] = \"{dock_page}\";\n\
inline constexpr char kReplayKitRepoPage[] = \"https://github.com/{repo_owner}/{repo_name}\";\n\
inline constexpr int kShareCoverTextMaxLength = {share_card_text};\n\
inline constexpr const char *kShareCoverBackgrounds[] = {{{cpp_backgrounds}}};\n\
inline constexpr wchar_t kToastAppId[] = L\"{toast_app_id}\";\n\
inline constexpr wchar_t kProgramPreviewMapping[] = L\"Local\\\\{preview_map}\";\n\
inline constexpr unsigned kProgramPreviewMappingBytes = {preview_bytes};\n\
inline constexpr unsigned kProgramPreviewHeaderBytes = {preview_header};\n\
inline constexpr int kProgramPreviewWidth = {preview_width};\n\
inline constexpr int kProgramPreviewJpegQuality = {preview_quality};\n\
{cpp_encoders}\n\
inline constexpr char kReplayKitFolder[] = \"{replaykit_folder}\";\n\
inline constexpr char kStateFolder[] = \"{state_folder}\";\n\
inline constexpr char kTempScratchFolder[] = \"{temp_scratch}\";\n\
inline constexpr char kTempClipBufferFolder[] = \"{temp_clip_buffer}\";\n\
inline constexpr const char *kSupportedLocales[] = {{{cpp_locales}}};\n\
inline constexpr char kFocusCardSourceName[] = \"{focus_name}\";\n\
inline constexpr char kSceneModuleKey[] = \"{scene_mod}\";\n\
inline constexpr char kUploadHotkeyKey[] = \"{upload_key}\";\n\
inline constexpr char kFocusCardSourceKind[] = \"{focus_kind}\";\n\
inline constexpr char kDisplayCaptureSourceName[] = \"{disp_cap}\";\n\
inline constexpr char kGameCaptureSourceName[] = \"{game_cap}\";\n\
inline constexpr char kWindowCaptureSourceName[] = \"{win_cap}\";\n\
inline constexpr char kObsLaunchArgs[] = \"{obs_args}\";\n\
inline constexpr char kMicSourceName[] = \"{mic_src}\";\n\
inline constexpr char kDesktopAudioSourceName[] = \"{desk_src}\";\n\
inline constexpr char kDiscordAudioSourceName[] = \"{disc_src}\";\n\
inline constexpr const char *kDiscordPrograms[] = {{{cpp_discord_programs}}};\n\
inline constexpr char kWasdSourceName[] = \"{wasd}\";\n\
inline constexpr char kMouseSourceName[] = \"{mouse}\";\n\
inline constexpr char kInputOverlayGroupName[] = \"{group}\";\n\
inline constexpr char kBongoSourceKind[] = \"{bongo}\";\n\
inline constexpr char kLegacyBongoSourceKind[] = \"{legacy_bongo}\";\n\
inline constexpr char kInputOverlaySourceKind[] = \"{io_kind}\";\n\
{cpp_windows}\n\
\n\
// the places each state file lived before the state folder, relative to the replaykit folder, newest first\n\
struct StateOldPlaces {{\n\
\tconst char *file;\n\
\tconst char *places[3];\n\
}};\n\
inline constexpr StateOldPlaces kStateOldPlaces[] = {{\n\
{cpp_places}\n\
}};\n\
\n\
}} // namespace rk\n\
\n",
        ipc_pipe = v::IPC_PIPE_NAME,
        ipc_line_bytes = v::IPC_PIPE_MAX_LINE_BYTES,
        settings_max_bytes = v::SETTINGS_FILE_MAX_BYTES,
        default_replay_secs = v::DEFAULT_REPLAY_SECONDS,
        replay_secs_min = v::LIMIT_REPLAY_SECONDS_MIN,
        replay_secs_max = v::LIMIT_REPLAY_SECONDS_MAX,
        switch_delay_default_ms = (v::DEFAULT_SCREENSHARE_SWITCH_DELAY_SECONDS * 1000.0).round() as i32,
        switch_delay_min_ms = (v::LIMIT_SCREENSHARE_SWITCH_DELAY_MIN * 1000.0).round() as i32,
        switch_delay_max_ms = (v::LIMIT_SCREENSHARE_SWITCH_DELAY_MAX * 1000.0).round() as i32,
        game_overrides_max = v::LIMIT_SCREENSHARE_GAME_OVERRIDES_MAX,
        wanted_monitor_key = v::OVERLAY_SCENE_WANTED_MONITOR_KEY,
        role_host_folder = v::OBS_EXIT_ROLE_HOST_FOLDER,
        role_host_exe = v::ROLE_HOST_EXE_NAME,
        role_host_export = v::ROLE_HOST_VERSION_EXPORT,
        role_host_arg = v::ROLE_HOST_HELPER_ARG,
        settings_file = v::STATE_LAYOUT_SETTINGS_FILE,
        helper_config_file = v::STATE_LAYOUT_HELPER_CONFIG_FILE,
        share_card_file = v::STATE_LAYOUT_SHARE_COVER_CARD_FILE,
        profile_pic_file = v::STATE_LAYOUT_PROFILE_PICTURE_FILE,
        window_state_file = v::STATE_LAYOUT_WINDOW_STATE_FILE,
        dock_uuid = v::CONTROLS_DOCK_UUID,
        dock_title = v::CONTROLS_DOCK_TITLE,
        dock_legacy = v::CONTROLS_DOCK_LEGACY_TITLE,
        dock_page = v::CONTROLS_DOCK_PAGE_PATH,
        repo_owner = v::REPLAYKIT_REPO_OWNER,
        repo_name = v::REPLAYKIT_REPO_NAME,
        share_card_text = v::LIMIT_SHARE_COVER_TEXT_MAX_LENGTH,
        toast_app_id = v::TOAST_IDENTITY_APP_ID,
        preview_map = v::PROGRAM_PREVIEW_MAPPING_NAME,
        preview_bytes = v::PROGRAM_PREVIEW_MAPPING_BYTES,
        preview_header = v::PROGRAM_PREVIEW_HEADER_BYTES,
        preview_width = v::PROGRAM_PREVIEW_WIDTH,
        preview_quality = v::PROGRAM_PREVIEW_JPEG_QUALITY,
        focus_name = v::OVERLAY_SCENE_FOCUS_CARD_SOURCE_NAME,
        scene_mod = v::OVERLAY_SCENE_SCENE_MODULE_KEY,
        upload_key = v::OVERLAY_SCENE_UPLOAD_HOTKEY_KEY,
        focus_kind = v::OVERLAY_SCENE_FOCUS_CARD_SOURCE_KIND,
        disp_cap = v::OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
        game_cap = v::OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME,
        win_cap = v::OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
        mic_src = v::OVERLAY_SCENE_MIC_SOURCE_NAME,
        desk_src = v::OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME,
        disc_src = v::OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME,
        wasd = v::OVERLAY_SCENE_WASD_SOURCE_NAME,
        mouse = v::OVERLAY_SCENE_MOUSE_SOURCE_NAME,
        group = v::OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME,
        bongo = v::OVERLAY_SCENE_BONGO_SOURCE_KIND,
        legacy_bongo = v::OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND,
        io_kind = v::OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND,
    );
    write_if_changed(&layout.generated.join("core").join("shared_values.hpp"), &shared_values_hpp)?;

    let helper_endpoint_js = format!(
        "// generated by xtask sync-shared from shared/src/values.rs -- edit that file, not this one\n\
window.RK_HELPER_ORIGIN = \"{origin}\";\n\
\n"
    );
    write_if_changed(&layout.generated.join("helper-endpoint.js"), &helper_endpoint_js)?;

    println!("    ReplayKit helper {origin}, saved state in {replaykit_folder}\\{state_folder}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_obs_audio_group_guid() {
        let got = format_cpp_guid(v::AUDIO_GROUP_OBS_SESSION_GROUP).unwrap();
        assert_eq!(
            got,
            "{0x3c7e91a4, 0x0b2d, 0x4f6e, {0x8a, 0x15, 0x7d, 0x9c, 0x2e, 0x4b, 0x6f, 0x02}}"
        );
    }
}
