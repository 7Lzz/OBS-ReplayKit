use self::obs_scene::*;
use self::validators::*;
use self::window_tokens::*;
pub mod obs_scene;
pub mod validators;
pub mod window_tokens;

pub use obs_scene::*;
pub use validators::*;
pub use window_tokens::*;

// replaykit_settings.json schema: defaults, per-field validation/coercion, normalization, read/write,
// icon helpers, auto-game-list window-token codec, and live OBS scene item helpers
use crate::config;
use crate::fonts;
use crate::locales;
use crate::log;
use crate::notifications;
use crate::pipe_client;
use crate::settings::{
    bridge, input_overlay_layouts, obs_config, recording,
    scene_json, store, themes,
};
use crate::shared::{overlay_scene, windows_env};
use crate::shared_values::*;
use crate::state::state;
use crate::win32;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_SEPARATE_AUDIO_TRACKS: bool = DEFAULT_RECORDING_SEPARATE_AUDIO_TRACKS;
pub const OUTPUT_DEVICE_RECORDING_MODE: &str = "output_device";
pub const DEFAULT_FPS: i32 = 60;
pub const DEFAULT_DOWNSCALE_HEIGHT: i32 = 1080;
pub const DEFAULT_DOWNSCALE_FILTER: &str = "lanczos";
pub const DEFAULT_DELETED_HISTORY_DAYS: i32 = 7;
pub const DEFAULT_GIF_FRAME_DELAY: i32 = 3;

pub const DOWNSCALE_HEIGHT_MIN: i32 = 240;
pub const DOWNSCALE_HEIGHT_MAX: i32 = 4320;
pub const SWITCH_DELAY_SECONDS_MIN: f64 = 0.05;
pub const SWITCH_DELAY_SECONDS_MAX: f64 = 5.0;
pub const BONGO_SPEED_MIN: f64 = 0.1;
pub const BONGO_SPEED_MAX: f64 = 3.0;
pub const DELETED_HISTORY_DAYS_MAX: i32 = 30;
pub const SCREENSHARE_GAME_OVERRIDES_MAX: usize = 32;
pub const FPS_DENOMINATOR_MAX: i32 = 1000;
pub const FPS_LEGACY_MAX: i32 = 1000;
pub const GAME_WINDOW_TITLE_MAX: usize = 160;
pub const GAME_WINDOW_CLASS_MAX: usize = 120;
pub const GAME_WINDOW_EXE_MAX: usize = 96;
pub const STORAGE_LIMIT_GB_MAX: i32 = 1_000_000;
pub const SHARE_COVER_LAYOUT_POSITION_MIN: f64 = 0.0;
pub const SHARE_COVER_LAYOUT_POSITION_MAX: f64 = 100.0;
pub const SHARE_COVER_LAYOUT_SCALE_MIN: i32 = 25;
pub const SHARE_COVER_LAYOUT_SCALE_MAX: i32 = 400;
pub const SHARE_COVER_LAYOUT_ROTATION_MIN: i32 = -180;
pub const SHARE_COVER_LAYOUT_ROTATION_MAX: i32 = 180;
pub const WANTED_MONITOR_KEY: &str = "replaykit_wanted_monitor_id";
pub const REPLAY_BUFFER_OUTPUT_NAME: &str = "Replay Buffer";

pub const APP_ICON_EXTS: &[&str] = &[".ico", ".png", ".jpg", ".jpeg", ".bmp"];
// time each gif frame shows, in hundredths of a second: only rates that divide 100 evenly play at an even pace (2 = 50 fps, 3 = 33 fps, 4 = 25 fps, 5 = 20 fps, 10 = 10 fps)
pub const GIF_FRAME_DELAYS: &[&str] = &["2", "3", "4", "5", "10"];

// the plugin only accepts a specific subset of transform fields in SetSceneItemTransform
// (a full GetSceneItemTransform readback includes derived/readonly fields like sourceWidth that the setter rejects)
pub const SETTABLE_TRANSFORM_KEYS: &[&str] = &[
    "positionX",
    "positionY",
    "scaleX",
    "scaleY",
    "rotation",
    "alignment",
    "boundsType",
    "boundsAlignment",
    "cropToBounds",
    "cropLeft",
    "cropRight",
    "cropTop",
    "cropBottom",
];

pub fn uses_output_device_recording(settings: &Value) -> bool {
    settings.get("recordingAudioMode").and_then(Value::as_str) == Some(OUTPUT_DEVICE_RECORDING_MODE)
}

pub fn default_share_cover_layout() -> Value {
    json!({
        "icon": { "x": 5.5, "y": 92.0, "scale": 40, "rotation": 0 },
        "text": { "x": 50.0, "y": 50.0, "scale": 100, "rotation": 0 },
    })
}

pub fn get_default_settings() -> Value {
    let mut open_clips = Map::new();
    open_clips.insert(DEFAULT_OPEN_CLIPS_MODIFIER.to_string(), Value::Bool(true));
    open_clips.insert("key".to_string(), Value::String(DEFAULT_OPEN_CLIPS_KEY.to_string()));

    json!({
        "recordingPreset": DEFAULT_RECORDING_PRESET,
        "compressionMode": DEFAULT_COMPRESSION_MODE,
        "codecPreference": DEFAULT_CODEC_PREFERENCE,
        "replaySeconds": DEFAULT_REPLAY_SECONDS,
        "fps": DEFAULT_FPS,
        "fpsNumerator": DEFAULT_FPS,
        "fpsDenominator": 1,
        "recordingScaleMode": recording::default_recording_scale_mode(),
        "downscaleHeight": DEFAULT_DOWNSCALE_HEIGHT,
        "downscaleFilter": DEFAULT_DOWNSCALE_FILTER,
        "recordingBuffer": bridge::CLIP_BUFFER_DISK,
        "showCursorDisplayCapture": true,
        "showCursorGameCapture": true,
        "showCursorWindowCapture": true,
        "captureDisplay": "primary",
        "clipDir": "",
        "storageLimitGb": 0,
        "storageCompressionType": "fast",
        "deletedHistoryDays": DEFAULT_DELETED_HISTORY_DAYS,
        "clipKeybind": { "key": DEFAULT_CLIP_KEY },
        "recordingKeybind": {},
        "openClipsKeybind": Value::Object(open_clips),
        "screenshotKeybind": {},
        "clipKeybindExtra": {},
        "recordingKeybindExtra": {},
        "recordingStopKeybind": Value::Null,
        "recordingStopKeybindExtra": Value::Null,
        "openClipsKeybindExtra": {},
        "screenshotKeybindExtra": {},
        "overlayStyle": DEFAULT_OVERLAY_STYLE,
        "bongoMode": DEFAULT_BONGO_MODE,
        "bongoKeys": {},
        "bongoLive2d": true,
        "bongoTrack": true,
        "bongoBreath": true,
        "bongoBlink": true,
        "bongoFaces": false,
        "bongoRelativeMouse": true,
        "bongoSpeed": 1.0,
        "inputOverlayKeyboard": overlay_scene::DEFAULT_KEYBOARD,
        "inputOverlayCustomKeys": input_overlay_layouts::DEFAULT_CUSTOM_KEYS,
        "inputOverlayMouse": overlay_scene::DEFAULT_MOUSE,
        "overlayOpacity": DEFAULT_OVERLAY_OPACITY,
        "overlayScale": DEFAULT_OVERLAY_SCALE,
        "overlayRotation": DEFAULT_OVERLAY_ROTATION,
        "overlayFlipH": DEFAULT_OVERLAY_FLIP_H,
        "overlayHueShift": DEFAULT_OVERLAY_HUE_SHIFT,
        "overlayColorMultiply": DEFAULT_OVERLAY_COLOR_MULTIPLY,
        "overlayColorAdd": DEFAULT_OVERLAY_COLOR_ADD,
        "overlayPosition": {},
        "obsStartupEnabled": DEFAULT_OBS_STARTUP_ENABLED,
        "runObsAsAdmin": false,
        "disableObsCloseWarning": DEFAULT_DISABLE_OBS_CLOSE_WARNING,
        "disableObsCrashPopup": true,
        "closeToTray": DEFAULT_CLOSE_TO_TRAY,
        "alwaysOnTop": false,
        "browserSleepSeconds": 30,
        "allowSleepWhileActive": DEFAULT_ALLOW_SLEEP_WHILE_ACTIVE,
        "pinObsTrayIcon": DEFAULT_PIN_OBS_TRAY_ICON,
        "clipNotificationEnabled": DEFAULT_CLIP_NOTIFICATION_ENABLED,
        "recordingNotificationEnabled": DEFAULT_RECORDING_NOTIFICATION_ENABLED,
        "hideNotificationsFromCapture": true,
        "autoCopyLink": true,
        "hevcFixEnabled": true,
        "linkNotificationEnabled": true,
        "startMinimized": true,
        "compressSkipFavorites": true,
        "developmentMode": false,
        "sdkMode": false,
        "checkObsUpdates": false,
        "logInterfaceEvents": false,
        "trimPreciseDefault": DEFAULT_TRIM_PRECISE_DEFAULT,
        "trimGpuEncode": true,
        "showCodecTags": false,
        "gameRecognition": true,
        "discordRichPresence": true,
        "cardDateFormat": "date",
        "uiFont": "Segoe UI",
        "editorAutoplay": false,
        "editorLoopPreview": false,
        "editorSeekStep": 5,
        "gifFrameDelay": DEFAULT_GIF_FRAME_DELAY,
        "editorWheelZoom": true,
        "editorZoomScaling": "smooth",
        "clipAntialiasing": "none",
        "debugLoggingEnabled": DEFAULT_DEBUG_LOGGING_ENABLED,
        "autoDeleteLogsOnLaunch": true,
        "lastUpdatePromptVersion": "",
        "clipSoundVolume": DEFAULT_CLIP_SOUND_VOLUME,
        "recordingSoundVolume": DEFAULT_RECORDING_SOUND_VOLUME,
        "micDeviceId": DEFAULT_MIC_DEVICE_ID,
        "micVolume": 100,
        "micNoiseSuppression": true,
        "micInputSensitivity": bridge::MIC_SENSITIVITY_DEFAULT,
        "desktopAudioVolume": 100,
        "discordAudioVolume": 100,
        "recordingAudioMode": "all",
        "recordingAudioApps": {},
        "recordingSeparateAudioTracks": DEFAULT_SEPARATE_AUDIO_TRACKS,
        "motionBlurEnabled": DEFAULT_MOTION_BLUR_ENABLED,
        "motionBlurStrength": DEFAULT_MOTION_BLUR_STRENGTH,
        "shareMode": DEFAULT_SHARE_MODE,
        "discord_screenshare_enabled": DEFAULT_DISCORD_SCREENSHARE_ENABLED,
        "discord_output_mode": DEFAULT_DISCORD_OUTPUT_MODE,
        "discord_projector_enabled": DEFAULT_DISCORD_PROJECTOR_ENABLED,
        "discord_projector_width": DEFAULT_DISCORD_PROJECTOR_WIDTH,
        "discord_projector_height": DEFAULT_DISCORD_PROJECTOR_HEIGHT,
        "discord_projector_visible_pixels": DEFAULT_DISCORD_PROJECTOR_VISIBLE_PIXELS,
        "discord_projector_monitor_index": DEFAULT_DISCORD_PROJECTOR_MONITOR_INDEX,
        "discord_projector_edge": DEFAULT_DISCORD_PROJECTOR_EDGE,
        "discord_projector_title_hint": DEFAULT_DISCORD_PROJECTOR_TITLE_HINT,
        "discord_projector_hide_taskbar": DEFAULT_DISCORD_PROJECTOR_HIDE_TASKBAR,
        "share_window_keep": DEFAULT_SHARE_WINDOW_KEEP,
        "share_cover_background": DEFAULT_SHARE_COVER_BACKGROUND,
        "share_cover_fit": DEFAULT_SHARE_COVER_FIT,
        "share_cover_text": Value::Null,
        "share_cover_text_color": DEFAULT_SHARE_COVER_TEXT_COLOR,
        "share_cover_box_color": DEFAULT_SHARE_COVER_BOX_COLOR,
        "share_cover_video_sound": DEFAULT_SHARE_COVER_VIDEO_SOUND,
        "share_cover_sound": DEFAULT_SHARE_COVER_SOUND,
        "share_cover_sound_volume": DEFAULT_SHARE_COVER_SOUND_VOLUME,
        "share_cover_layout": default_share_cover_layout(),
        "screenshareCaptureMode": DEFAULT_SCREENSHARE_CAPTURE_MODE,
        "screenshareGameWindow": DEFAULT_SCREENSHARE_GAME_WINDOW,
        "screenshareGameOverrides": [],
        "screenshareAutoGameKeepFocused": DEFAULT_SCREENSHARE_AUTO_GAME_KEEP_FOCUSED,
        "screenshareAutoGameOutOfFocus": DEFAULT_SCREENSHARE_AUTO_GAME_OUT_OF_FOCUS,
        "screenshareSwitchDelaySeconds": 1.0,
        "appIcon": "default",
        "appIconCustomPath": "",
        "appIconRecordingDot": true,
        "theme": "default",
        "themeCustom": themes::default_custom(),
        "interfaceLayout": "clean",
        "setupWizardPending": false,
    })
}

pub fn get_setting_limits() -> Value {
    json!({
        "replaySeconds": { "min": LIMIT_REPLAY_SECONDS_MIN, "max": LIMIT_REPLAY_SECONDS_MAX },
        "fps": { "min": LIMIT_FPS_MIN, "max": LIMIT_FPS_MAX },
        "storageLimitGb": { "min": 0, "max": STORAGE_LIMIT_GB_MAX },
        "downscaleHeight": { "min": DOWNSCALE_HEIGHT_MIN, "max": DOWNSCALE_HEIGHT_MAX },
        "screenshareSwitchDelaySeconds": { "min": SWITCH_DELAY_SECONDS_MIN, "max": SWITCH_DELAY_SECONDS_MAX },
        "clipSoundVolume": { "min": LIMIT_SOUND_VOLUME_MIN, "max": LIMIT_SOUND_VOLUME_MAX },
        "recordingSoundVolume": { "min": LIMIT_SOUND_VOLUME_MIN, "max": LIMIT_SOUND_VOLUME_MAX },
        "share_cover_sound_volume": { "min": LIMIT_SOUND_VOLUME_MIN, "max": LIMIT_SOUND_VOLUME_MAX },
        "share_cover_layout_position": { "min": SHARE_COVER_LAYOUT_POSITION_MIN, "max": SHARE_COVER_LAYOUT_POSITION_MAX },
        "share_cover_layout_scale": { "min": SHARE_COVER_LAYOUT_SCALE_MIN, "max": SHARE_COVER_LAYOUT_SCALE_MAX },
        "share_cover_layout_rotation": { "min": SHARE_COVER_LAYOUT_ROTATION_MIN, "max": SHARE_COVER_LAYOUT_ROTATION_MAX },
        "desktopAudioVolume": { "min": 0, "max": bridge::MIC_VOLUME_MAX },
        "discordAudioVolume": { "min": 0, "max": bridge::MIC_VOLUME_MAX },
        "micVolume": { "min": 0, "max": bridge::MIC_VOLUME_MAX },
        "micInputSensitivity": { "min": bridge::MIC_SENSITIVITY_MIN, "max": bridge::MIC_SENSITIVITY_MAX },
        "bongoSpeed": { "min": BONGO_SPEED_MIN, "max": BONGO_SPEED_MAX },
        "overlayOpacity": { "min": LIMIT_OVERLAY_OPACITY_MIN, "max": LIMIT_OVERLAY_OPACITY_MAX },
        "overlayScale": { "min": LIMIT_OVERLAY_SCALE_MIN, "max": LIMIT_OVERLAY_SCALE_MAX },
        "overlayRotation": { "min": LIMIT_OVERLAY_ROTATION_MIN, "max": LIMIT_OVERLAY_ROTATION_MAX },
        "overlayHueShift": { "min": LIMIT_OVERLAY_HUE_SHIFT_MIN, "max": LIMIT_OVERLAY_HUE_SHIFT_MAX },
        "motionBlurStrength": { "min": LIMIT_MOTION_BLUR_STRENGTH_MIN, "max": LIMIT_MOTION_BLUR_STRENGTH_MAX },
    })
}

// a page of another release can still send a value this one refuses, so the reason reaches it as a message

pub fn normalize_checked(raw: &Value) -> Result<Value, String> {
    let defaults_val = get_default_settings();
    let defaults = defaults_val.as_object().unwrap();
    let mut data = defaults.clone();
    let raw_obj = raw.as_object();
    if let Some(r) = raw_obj {
        for (k, v) in r {
            data.insert(k.clone(), v.clone());
        }
    }

    let def_str = |k: &str| defaults.get(k).and_then(Value::as_str).unwrap_or("");
    let def_i32 = |k: &str| defaults.get(k).and_then(Value::as_i64).unwrap_or(0) as i32;
    let def_f64 = |k: &str| defaults.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let def_bool = |k: &str| defaults.get(k).and_then(Value::as_bool).unwrap_or(false);

    let preset = get_enum_setting(&data, "recordingPreset", def_str("recordingPreset"), &["performance", "balanced", "quality"])?;
    let comp_def = if preset == "performance" {
        "lower_gpu"
    } else if preset == "quality" {
        "smaller_files"
    } else {
        "balanced"
    };
    let compression = get_enum_setting(&data, "compressionMode", comp_def, LIMIT_COMPRESSION_MODES)?;
    let clip_dir = resolve_clip_dir_setting(data.get("clipDir").and_then(Value::as_str))?;
    let replay_seconds = get_int_setting(
        &data,
        "replaySeconds",
        def_i32("replaySeconds"),
        LIMIT_REPLAY_SECONDS_MIN,
        LIMIT_REPLAY_SECONDS_MAX,
    )?;

    let mut share_mode = get_enum_setting(
        &data,
        "shareMode",
        def_str("shareMode"),
        &["projector", "share_bridge", "virtual_camera_legacy", "vcam", "screenshare"],
    )?;
    if share_mode != "projector" {
        log::write(&format!("Discord shareMode '{share_mode}' ignored; it always reads projector now."));
        share_mode = "projector".into();
    }
    let mut discord_output_mode = get_enum_setting(
        &data,
        "discord_output_mode",
        def_str("discord_output_mode"),
        &["projector", "share_bridge", "virtual_camera_legacy"],
    )?;
    if discord_output_mode != "projector" {
        log::write(&format!(
            "Discord output mode '{discord_output_mode}' ignored; it always reads projector now."
        ));
        discord_output_mode = "projector".into();
    }

    let mut codec_pref = get_enum_setting(
        &data,
        "codecPreference",
        def_str("codecPreference"),
        &["h264", "h265", "auto", "av1"],
    )?;
    if codec_pref == "auto" || codec_pref == "av1" {
        codec_pref = DEFAULT_CODEC_PREFERENCE.into();
    }

    let dev_mode = if raw_obj.is_none_or(|r| !r.contains_key("developmentMode"))
        && get_bool_setting(&data, "debugLoggingEnabled", false)?
    {
        true
    } else {
        get_bool_setting(&data, "developmentMode", def_bool("developmentMode"))?
    };

    let interface_layout = get_enum_setting(
        &data,
        "interfaceLayout",
        def_str("interfaceLayout"),
        &["clean", "classic"],
    )?;

    let start_minimized = if raw_obj.is_none_or(|r| !r.contains_key("startMinimized")) {
        obs_config::read_obs_start_minimized().unwrap_or_else(|| def_bool("startMinimized"))
    } else {
        get_bool_setting(&data, "startMinimized", def_bool("startMinimized"))?
    };

    let fps_raw = get_int_setting(&data, "fps", def_i32("fps"), LIMIT_FPS_MIN, FPS_LEGACY_MAX)?;
    let fps = fps_raw.min(LIMIT_FPS_MAX);
    let fps_num_raw = get_int_setting(&data, "fpsNumerator", fps_raw, LIMIT_FPS_MIN, FPS_LEGACY_MAX)?;
    let fps_numerator = fps_num_raw.min(LIMIT_FPS_MAX);

    let kb_ids: Vec<&str> = overlay_scene::KEYBOARDS.iter().map(|l| l.id).collect();
    let mouse_ids: Vec<&str> = overlay_scene::MICE.iter().map(|l| l.id).collect();
    let custom_icon_raw = strip_wrapping_quotes(
        data.get("appIconCustomPath")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let custom_icon_checked = strip_wrapping_quotes(&get_text_setting(
        &data,
        "appIconCustomPath",
        def_str("appIconCustomPath"),
        1024,
    )?);

    let gif_delay_str = get_enum_setting(
        &data,
        "gifFrameDelay",
        &def_i32("gifFrameDelay").to_string(),
        GIF_FRAME_DELAYS,
    )?;
    let gif_frame_delay: i32 = gif_delay_str.parse().unwrap_or(DEFAULT_GIF_FRAME_DELAY);

    let rec_stop = match data.get("recordingStopKeybind") {
        Some(v @ Value::Object(_)) => normalize_recording_keybind(Some(v))?,
        _ => Value::Null,
    };
    let rec_stop_extra = match data.get("recordingStopKeybindExtra") {
        Some(v @ Value::Object(_)) => normalize_extra_keybind(Some(v), "recordingStopKeybindExtra")?,
        _ => Value::Null,
    };

    Ok(json!({
        "recordingPreset": preset,
        "compressionMode": compression,
        "codecPreference": codec_pref,
        "replaySeconds": replay_seconds,
        "fps": fps,
        "fpsNumerator": fps_numerator,
        "fpsDenominator": get_int_setting(&data, "fpsDenominator", def_i32("fpsDenominator"), 1, FPS_DENOMINATOR_MAX)?,
        "recordingScaleMode": get_enum_setting(&data, "recordingScaleMode", def_str("recordingScaleMode"), &["native", "downscale"])?,
        "downscaleHeight": get_int_setting(&data, "downscaleHeight", def_i32("downscaleHeight"), DOWNSCALE_HEIGHT_MIN, DOWNSCALE_HEIGHT_MAX)?,
        "downscaleFilter": get_enum_setting(&data, "downscaleFilter", def_str("downscaleFilter"), &["bilinear", "area", "bicubic", "lanczos"])?,
        "recordingBuffer": get_enum_setting(&data, "recordingBuffer", def_str("recordingBuffer"), &[bridge::CLIP_BUFFER_DISK, bridge::CLIP_BUFFER_MEMORY])?,
        "showCursorDisplayCapture": get_bool_setting(&data, "showCursorDisplayCapture", def_bool("showCursorDisplayCapture"))?,
        "showCursorGameCapture": get_bool_setting(&data, "showCursorGameCapture", def_bool("showCursorGameCapture"))?,
        "showCursorWindowCapture": get_bool_setting(&data, "showCursorWindowCapture", def_bool("showCursorWindowCapture"))?,
        "captureDisplay": normalize_capture_display(data.get("captureDisplay")),
        "clipDir": clip_dir,
        "storageLimitGb": get_int_setting(&data, "storageLimitGb", def_i32("storageLimitGb"), 0, STORAGE_LIMIT_GB_MAX)?,
        "storageCompressionType": get_enum_setting(&data, "storageCompressionType", def_str("storageCompressionType"), &["fast", "smaller"])?,
        "deletedHistoryDays": get_int_setting(&data, "deletedHistoryDays", def_i32("deletedHistoryDays"), 0, DELETED_HISTORY_DAYS_MAX)?,
        "clipKeybind": normalize_clip_keybind(data.get("clipKeybind"))?,
        "recordingKeybind": normalize_recording_keybind(data.get("recordingKeybind"))?,
        "openClipsKeybind": normalize_open_clips_keybind(data.get("openClipsKeybind"))?,
        "clipKeybindExtra": normalize_extra_keybind(data.get("clipKeybindExtra"), "clipKeybindExtra")?,
        "recordingKeybindExtra": normalize_extra_keybind(data.get("recordingKeybindExtra"), "recordingKeybindExtra")?,
        "recordingStopKeybind": rec_stop,
        "recordingStopKeybindExtra": rec_stop_extra,
        "openClipsKeybindExtra": normalize_extra_keybind(data.get("openClipsKeybindExtra"), "openClipsKeybindExtra")?,
        "screenshotKeybind": normalize_extra_keybind(data.get("screenshotKeybind"), "screenshotKeybind")?,
        "screenshotKeybindExtra": normalize_extra_keybind(data.get("screenshotKeybindExtra"), "screenshotKeybindExtra")?,
        "overlayStyle": get_enum_setting(&data, "overlayStyle", def_str("overlayStyle"), LIMIT_OVERLAY_STYLES)?,
        "overlayOpacity": get_int_setting(&data, "overlayOpacity", def_i32("overlayOpacity"), LIMIT_OVERLAY_OPACITY_MIN, LIMIT_OVERLAY_OPACITY_MAX)?,
        "overlayScale": get_int_setting(&data, "overlayScale", def_i32("overlayScale"), LIMIT_OVERLAY_SCALE_MIN, LIMIT_OVERLAY_SCALE_MAX)?,
        "overlayRotation": get_int_setting(&data, "overlayRotation", DEFAULT_OVERLAY_ROTATION, LIMIT_OVERLAY_ROTATION_MIN, LIMIT_OVERLAY_ROTATION_MAX)?,
        "overlayFlipH": get_bool_setting(&data, "overlayFlipH", def_bool("overlayFlipH"))?,
        "bongoMode": get_enum_setting(&data, "bongoMode", def_str("bongoMode"), LIMIT_BONGO_MODES)?,
        "bongoKeys": scene_json::normalize_bongo_keys(data.get("bongoKeys")),
        "bongoLive2d": get_bool_setting(&data, "bongoLive2d", def_bool("bongoLive2d"))?,
        "bongoTrack": get_bool_setting(&data, "bongoTrack", def_bool("bongoTrack"))?,
        "bongoBreath": get_bool_setting(&data, "bongoBreath", def_bool("bongoBreath"))?,
        "bongoBlink": get_bool_setting(&data, "bongoBlink", def_bool("bongoBlink"))?,
        "bongoFaces": get_bool_setting(&data, "bongoFaces", def_bool("bongoFaces"))?,
        "bongoRelativeMouse": get_bool_setting(&data, "bongoRelativeMouse", def_bool("bongoRelativeMouse"))?,
        "bongoSpeed": get_float_setting(&data, "bongoSpeed", def_f64("bongoSpeed"), BONGO_SPEED_MIN, BONGO_SPEED_MAX)?,
        "inputOverlayKeyboard": get_enum_setting(&data, "inputOverlayKeyboard", def_str("inputOverlayKeyboard"), &kb_ids)?,
        "inputOverlayCustomKeys": input_overlay_layouts::normalize_custom_keys(data.get("inputOverlayCustomKeys")),
        "inputOverlayMouse": get_enum_setting(&data, "inputOverlayMouse", def_str("inputOverlayMouse"), &mouse_ids)?,
        "overlayHueShift": get_float_setting(&data, "overlayHueShift", def_f64("overlayHueShift"), LIMIT_OVERLAY_HUE_SHIFT_MIN, LIMIT_OVERLAY_HUE_SHIFT_MAX)?,
        "overlayColorMultiply": get_hex_color_setting(&data, "overlayColorMultiply", def_str("overlayColorMultiply"))?,
        "overlayColorAdd": get_hex_color_setting(&data, "overlayColorAdd", def_str("overlayColorAdd"))?,
        "overlayPosition": normalize_overlay_position(data.get("overlayPosition")),
        "obsStartupEnabled": get_bool_setting(&data, "obsStartupEnabled", def_bool("obsStartupEnabled"))?,
        "runObsAsAdmin": get_bool_setting(&data, "runObsAsAdmin", def_bool("runObsAsAdmin"))?,
        "disableObsCloseWarning": get_bool_setting(&data, "disableObsCloseWarning", def_bool("disableObsCloseWarning"))?,
        "disableObsCrashPopup": get_bool_setting(&data, "disableObsCrashPopup", def_bool("disableObsCrashPopup"))?,
        "closeToTray": get_bool_setting(&data, "closeToTray", def_bool("closeToTray"))?,
        "alwaysOnTop": get_bool_setting(&data, "alwaysOnTop", def_bool("alwaysOnTop"))?,
        "browserSleepSeconds": get_int_setting(&data, "browserSleepSeconds", def_i32("browserSleepSeconds"), 0, 86400)?,
        "allowSleepWhileActive": get_bool_setting(&data, "allowSleepWhileActive", def_bool("allowSleepWhileActive"))?,
        "pinObsTrayIcon": get_bool_setting(&data, "pinObsTrayIcon", def_bool("pinObsTrayIcon"))?,
        "clipNotificationEnabled": get_bool_setting(&data, "clipNotificationEnabled", def_bool("clipNotificationEnabled"))?,
        "recordingNotificationEnabled": get_bool_setting(&data, "recordingNotificationEnabled", def_bool("recordingNotificationEnabled"))?,
        "hideNotificationsFromCapture": get_bool_setting(&data, "hideNotificationsFromCapture", def_bool("hideNotificationsFromCapture"))?,
        "autoCopyLink": get_bool_setting(&data, "autoCopyLink", def_bool("autoCopyLink"))?,
        "hevcFixEnabled": get_bool_setting(&data, "hevcFixEnabled", def_bool("hevcFixEnabled"))?,
        "linkNotificationEnabled": get_bool_setting(&data, "linkNotificationEnabled", def_bool("linkNotificationEnabled"))?,
        "startMinimized": start_minimized,
        "compressSkipFavorites": get_bool_setting(&data, "compressSkipFavorites", def_bool("compressSkipFavorites"))?,
        "developmentMode": dev_mode,
        "sdkMode": get_bool_setting(&data, "sdkMode", def_bool("sdkMode"))?,
        "checkObsUpdates": get_bool_setting(&data, "checkObsUpdates", def_bool("checkObsUpdates"))?,
        "logInterfaceEvents": get_bool_setting(&data, "logInterfaceEvents", def_bool("logInterfaceEvents"))?,
        "trimPreciseDefault": DEFAULT_TRIM_PRECISE_DEFAULT,
        "trimGpuEncode": get_bool_setting(&data, "trimGpuEncode", def_bool("trimGpuEncode"))?,
        "showCodecTags": get_bool_setting(&data, "showCodecTags", def_bool("showCodecTags"))?,
        "gameRecognition": get_bool_setting(&data, "gameRecognition", def_bool("gameRecognition"))?,
        "discordRichPresence": get_bool_setting(&data, "discordRichPresence", def_bool("discordRichPresence"))?,
        "cardDateFormat": get_enum_setting(&data, "cardDateFormat", def_str("cardDateFormat"), &["relative", "date", "datetime", "short"])?,
        "uiFont": get_enum_setting(&data, "uiFont", def_str("uiFont"), fonts::FAMILIES)?,
        "editorAutoplay": get_bool_setting(&data, "editorAutoplay", def_bool("editorAutoplay"))?,
        "editorLoopPreview": get_bool_setting(&data, "editorLoopPreview", def_bool("editorLoopPreview"))?,
        "editorSeekStep": get_int_setting(&data, "editorSeekStep", def_i32("editorSeekStep"), 1, 60)?,
        "gifFrameDelay": gif_frame_delay,
        "editorWheelZoom": get_bool_setting(&data, "editorWheelZoom", def_bool("editorWheelZoom"))?,
        "editorZoomScaling": get_enum_setting(&data, "editorZoomScaling", def_str("editorZoomScaling"), &["smooth", "sharp"])?,
        "clipAntialiasing": get_enum_setting(&data, "clipAntialiasing", def_str("clipAntialiasing"), &["none", "msaa", "fxaa"])?,
        "debugLoggingEnabled": get_bool_setting(&data, "debugLoggingEnabled", def_bool("debugLoggingEnabled"))?,
        "autoDeleteLogsOnLaunch": get_bool_setting(&data, "autoDeleteLogsOnLaunch", def_bool("autoDeleteLogsOnLaunch"))?,
        "lastUpdatePromptVersion": get_version_marker_setting(&data, "lastUpdatePromptVersion", def_str("lastUpdatePromptVersion"))?,
        "clipSoundVolume": get_int_setting(&data, "clipSoundVolume", def_i32("clipSoundVolume"), LIMIT_SOUND_VOLUME_MIN, LIMIT_SOUND_VOLUME_MAX)?,
        "recordingSoundVolume": get_int_setting(&data, "recordingSoundVolume", def_i32("recordingSoundVolume"), LIMIT_SOUND_VOLUME_MIN, LIMIT_SOUND_VOLUME_MAX)?,
        "micDeviceId": normalize_mic_device_id(data.get("micDeviceId").and_then(Value::as_str)),
        "micVolume": get_int_setting(&data, "micVolume", def_i32("micVolume"), 0, bridge::MIC_VOLUME_MAX)?,
        "micNoiseSuppression": get_bool_setting(&data, "micNoiseSuppression", def_bool("micNoiseSuppression"))?,
        "micInputSensitivity": get_int_setting(&data, "micInputSensitivity", def_i32("micInputSensitivity"), bridge::MIC_SENSITIVITY_MIN, bridge::MIC_SENSITIVITY_MAX)?,
        "desktopAudioVolume": get_int_setting(&data, "desktopAudioVolume", def_i32("desktopAudioVolume"), 0, bridge::MIC_VOLUME_MAX)?,
        "discordAudioVolume": get_int_setting(&data, "discordAudioVolume", def_i32("discordAudioVolume"), 0, bridge::MIC_VOLUME_MAX)?,
        "recordingAudioMode": get_enum_setting(&data, "recordingAudioMode", def_str("recordingAudioMode"), &["all", "specific", OUTPUT_DEVICE_RECORDING_MODE])?,
        "recordingAudioApps": Value::Object(bridge::normalize_audio_app_choices(data.get("recordingAudioApps"))),
        "recordingSeparateAudioTracks": get_bool_setting(&data, "recordingSeparateAudioTracks", def_bool("recordingSeparateAudioTracks"))?,
        "motionBlurEnabled": get_bool_setting(&data, "motionBlurEnabled", def_bool("motionBlurEnabled"))?,
        "motionBlurStrength": get_float_setting(&data, "motionBlurStrength", def_f64("motionBlurStrength"), LIMIT_MOTION_BLUR_STRENGTH_MIN, LIMIT_MOTION_BLUR_STRENGTH_MAX)?,
        "shareMode": share_mode,
        "discord_screenshare_enabled": get_bool_setting(&data, "discord_screenshare_enabled", def_bool("discord_screenshare_enabled"))?,
        "discord_output_mode": discord_output_mode,
        "discord_projector_enabled": get_bool_setting(&data, "discord_projector_enabled", def_bool("discord_projector_enabled"))?,
        "discord_projector_width": get_int_setting(&data, "discord_projector_width", def_i32("discord_projector_width"), 0, LIMIT_DISCORD_PROJECTOR_WIDTH_MAX)?,
        "discord_projector_height": get_int_setting(&data, "discord_projector_height", def_i32("discord_projector_height"), 0, LIMIT_DISCORD_PROJECTOR_HEIGHT_MAX)?,
        "discord_projector_visible_pixels": get_int_setting(&data, "discord_projector_visible_pixels", def_i32("discord_projector_visible_pixels"), 0, LIMIT_DISCORD_PROJECTOR_VISIBLE_PIXELS_MAX)?,
        "discord_projector_monitor_index": get_int_setting(&data, "discord_projector_monitor_index", def_i32("discord_projector_monitor_index"), 0, LIMIT_DISCORD_PROJECTOR_MONITOR_INDEX_MAX)?,
        "discord_projector_edge": get_enum_setting(&data, "discord_projector_edge", def_str("discord_projector_edge"), LIMIT_DISCORD_PROJECTOR_EDGES)?,
        "discord_projector_title_hint": get_text_setting(&data, "discord_projector_title_hint", def_str("discord_projector_title_hint"), LIMIT_DISCORD_PROJECTOR_TITLE_HINT_MAX_LENGTH as usize)?,
        "discord_projector_hide_taskbar": DEFAULT_DISCORD_PROJECTOR_HIDE_TASKBAR,
        "share_window_keep": get_enum_setting(&data, "share_window_keep", def_str("share_window_keep"), LIMIT_SHARE_WINDOW_KEEP_CHOICES)?,
        "share_cover_background": get_enum_setting(&data, "share_cover_background", def_str("share_cover_background"), LIMIT_SHARE_COVER_BACKGROUNDS)?,
        "share_cover_fit": get_enum_setting(&data, "share_cover_fit", def_str("share_cover_fit"), LIMIT_SHARE_COVER_FITS)?,
        "share_cover_text": normalize_share_cover_text(raw_obj)?,
        "share_cover_text_color": get_alpha_color_setting(&data, "share_cover_text_color", def_str("share_cover_text_color"))?,
        "share_cover_box_color": get_alpha_color_setting(&data, "share_cover_box_color", def_str("share_cover_box_color"))?,
        "share_cover_video_sound": get_bool_setting(&data, "share_cover_video_sound", def_bool("share_cover_video_sound"))?,
        "share_cover_sound": get_enum_setting(&data, "share_cover_sound", def_str("share_cover_sound"), LIMIT_SHARE_COVER_SOUNDS)?,
        "share_cover_sound_volume": get_int_setting(&data, "share_cover_sound_volume", def_i32("share_cover_sound_volume"), LIMIT_SOUND_VOLUME_MIN, LIMIT_SOUND_VOLUME_MAX)?,
        "share_cover_layout": normalize_share_cover_layout(data.get("share_cover_layout")),
        "screenshareCaptureMode": get_enum_setting(&data, "screenshareCaptureMode", def_str("screenshareCaptureMode"), LIMIT_SCREENSHARE_CAPTURE_MODES)?,
        "screenshareGameWindow": get_text_setting(&data, "screenshareGameWindow", def_str("screenshareGameWindow"), LIMIT_SCREENSHARE_GAME_WINDOW_MAX_LENGTH as usize)?,
        "screenshareGameOverrides": normalize_screenshare_game_overrides(data.get("screenshareGameOverrides"))?,
        "screenshareAutoGameKeepFocused": get_bool_setting(&data, "screenshareAutoGameKeepFocused", def_bool("screenshareAutoGameKeepFocused"))?,
        "screenshareAutoGameOutOfFocus": get_bool_setting(&data, "screenshareAutoGameOutOfFocus", def_bool("screenshareAutoGameOutOfFocus"))?,
        "screenshareSwitchDelaySeconds": get_float_setting(&data, "screenshareSwitchDelaySeconds", def_f64("screenshareSwitchDelaySeconds"), SWITCH_DELAY_SECONDS_MIN, SWITCH_DELAY_SECONDS_MAX)?,
        "appIcon": normalize_app_icon(data.get("appIcon").and_then(Value::as_str), &custom_icon_raw),
        "appIconCustomPath": custom_icon_checked,
        "appIconRecordingDot": get_bool_setting(&data, "appIconRecordingDot", def_bool("appIconRecordingDot"))?,
        "theme": normalize_theme(data.get("theme").and_then(Value::as_str)),
        "themeCustom": normalize_theme_custom(data.get("themeCustom"), &defaults["themeCustom"]),
        "interfaceLayout": if dev_mode { interface_layout } else { def_str("interfaceLayout").to_string() },
        "setupWizardPending": get_bool_setting(&data, "setupWizardPending", def_bool("setupWizardPending"))?,
    }))
}

pub fn normalize(raw: &Value) -> Value {
    normalize_checked(raw).unwrap_or_else(|_| get_default_settings())
}

fn set_aside_unreadable_settings(path: &Path, err: &str) -> Result<Value, String> {
    let aside = PathBuf::from(format!("{}.unreadable", path.to_string_lossy()));
    store::with_gate(|| {
        if path.is_file() {
            if let Ok(text) = fs::read_to_string(path)
                && let Ok(parsed) = serde_json::from_str::<Value>(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
                && parsed.is_object()
            {
                return normalize_checked(&parsed);
            }
            let _ = win32::move_file_replace(path, &aside);
            log::write(&format!(
                "Read-ReplayKitSettings: the settings file was not json ({err}), kept it as {} and went back to the defaults.",
                aside.display()
            ));
            let aside_name = aside
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("replaykit_settings.json.unreadable")
                .to_string();
            notifications::add(
                "warning",
                "settings-unreadable",
                &locales::message("settings.replaykitSettingsWereReset", &[]),
                &locales::message("settings.theSettingsFileCouldNotBe", &[("file", aside_name)]),
                "",
                None,
            );
        }
        normalize_checked(&json!({}))
    })
}

pub fn read_settings_checked() -> Result<Value, String> {
    let path = config::get_settings_path();
    if !path.is_file() {
        return normalize_checked(&json!({}));
    }
    let meta = fs::metadata(&path).map_err(|e| {
        let msg = e.to_string();
        log::write(&format!("Read-ReplayKitSettings failed: {msg}"));
        locales::message("settings.settingsFileInvalidError", &[("error", msg)])
    })?;
    if meta.len() > 65536 {
        let msg = locales::message("settings.settingsFileIsTooLarge", &[]);
        log::write(&format!("Read-ReplayKitSettings failed: {msg}"));
        return Err(locales::message("settings.settingsFileInvalidError", &[("error", msg)]));
    }
    let text = fs::read_to_string(&path).map_err(|e| {
        let msg = e.to_string();
        log::write(&format!("Read-ReplayKitSettings failed: {msg}"));
        locales::message("settings.settingsFileInvalidError", &[("error", msg)])
    })?;
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    if clean.trim().is_empty() {
        return normalize_checked(&json!({}));
    }
    let result = match serde_json::from_str::<Value>(clean) {
        Ok(v) if v.is_object() => normalize_checked(&v),
        Ok(_) => set_aside_unreadable_settings(&path, "expected JSON object"),
        Err(e) => set_aside_unreadable_settings(&path, &e.to_string()),
    };
    result.map_err(|e| {
        log::write(&format!("Read-ReplayKitSettings failed: {e}"));
        locales::message("settings.settingsFileInvalidError", &[("error", e)])
    })
}

pub fn read_settings() -> Value {
    read_settings_checked().unwrap_or_else(|_| get_default_settings())
}

pub fn write_settings(settings: &Value) {
    store::with_gate(|| {
        let path = config::get_settings_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let text = serde_json::to_string_pretty(settings).unwrap_or_else(|_| "{}".into());
        if let Err(e) = config::write_utf8(&path, &text) {
            log::write(&format!("WriteSettings failed: {e}"));
        }
        sync_clip_dir_to_runtime_config(settings);
        let rec = settings
            .get("gameRecognition")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        crate::games::clip_games::set_recognition(rec);
        let rpc = settings
            .get("discordRichPresence")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        crate::discord::discord_presence::set_enabled(rpc);
        crate::update::obs_update::set_enabled(development_flag(settings, "checkObsUpdates"));
    });
    pipe_client::send_poll_settings();
}

pub fn sync_clip_dir_to_runtime_config(settings: &Value) {
    let clip_dir = settings
        .get("clipDir")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut g = state().config.lock().unwrap_or_else(|e| e.into_inner());
    if g.config.get("clipDir").and_then(Value::as_str) != Some(clip_dir.as_str()) {
        g.config.insert("clipDir".into(), Value::String(clip_dir));
    }
}

// whether the first-run setup wizard still needs to be shown. fail-closed: any read error -> not pending,
// so a broken settings file never traps the user in a wizard loop.
pub fn get_setup_state() -> Value {
    let pending = match read_settings_checked() {
        Ok(s) => s
            .get("setupWizardPending")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        Err(e) => {
            log::write(&format!("GetSetupState: {e}"));
            false
        }
    };
    let (deferred, already_opened) = {
        let g = state().update_check.lock().unwrap_or_else(|e| e.into_inner());
        (g.startup_update_pending, g.setup_wizard_opened)
    };
    if pending && already_opened {
        return json!({ "ok": true, "pending": false, "alreadyOpened": true });
    }
    // an update wins the race: report not-pending so nothing opens the wizard now, and leave the flag set in settings so the wizard opens on the next launch once the install has landed
    if pending && deferred {
        return json!({ "ok": true, "pending": false, "deferredForUpdate": true });
    }
    json!({ "ok": true, "pending": pending })
}

pub fn set_setup_complete() -> Result<Value, String> {
    store::with_gate(|| {
        let mut settings = read_settings_checked()?;
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("setupWizardPending".into(), Value::Bool(false));
        }
        write_settings(&settings);
        Ok(json!({ "ok": true }))
    })
}

pub fn get_compress_skip_favorites() -> bool {
    read_settings_checked()
        .ok()
        .and_then(|s| s.get("compressSkipFavorites").and_then(Value::as_bool))
        .unwrap_or(true)
}

pub fn get_storage_compression_type() -> String {
    read_settings()
        .get("storageCompressionType")
        .and_then(Value::as_str)
        .unwrap_or("fast")
        .to_string()
}

pub fn get_gif_frame_delay() -> i32 {
    read_settings_checked()
        .ok()
        .and_then(|s| s.get("gifFrameDelay").and_then(Value::as_i64))
        .map(|v| v as i32)
        .unwrap_or(DEFAULT_GIF_FRAME_DELAY)
}

pub fn get_deleted_history_days() -> i32 {
    read_settings_checked()
        .ok()
        .and_then(|s| s.get("deletedHistoryDays").and_then(Value::as_i64))
        .map(|v| v as i32)
        .unwrap_or(DEFAULT_DELETED_HISTORY_DAYS)
}

pub fn get_trim_gpu_encode() -> bool {
    read_settings_checked()
        .ok()
        .and_then(|s| s.get("trimGpuEncode").and_then(Value::as_bool))
        .unwrap_or(true)
}

pub fn get_codec_preference() -> String {
    read_settings_checked()
        .ok()
        .and_then(|s| s.get("codecPreference").and_then(Value::as_str).map(ToOwned::to_owned))
        .unwrap_or_else(|| DEFAULT_CODEC_PREFERENCE.into())
}

pub fn development_flag(settings: &Value, key: &str) -> bool {
    settings.get("developmentMode").and_then(Value::as_bool).unwrap_or(false)
        && settings.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn get_storage_limit_gb() -> i64 {
    read_settings_checked()
        .ok()
        .and_then(|s| s.get("storageLimitGb").and_then(Value::as_i64))
        .unwrap_or(0)
        .max(0)
}

pub fn keep_legacy_default_clip_dir() {
    if !config::get_settings_path().is_file() {
        return;
    }
    let Ok(mut settings) = read_settings_checked() else {
        return;
    };
    if !settings
        .get("clipDir")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return;
    }
    let Some(legacy) = windows_env::legacy_clip_dir_with_clips() else {
        return;
    };
    let legacy_s = legacy.to_string_lossy().to_string();
    if let Some(obj) = settings.as_object_mut() {
        obj.insert("clipDir".into(), Value::String(legacy_s.replace('\\', "/")));
    }
    write_settings(&settings);
    log::write(&format!(
        "clip folder: kept {legacy_s}, the default before it followed the videos known folder"
    ));
}

// Auto Game List window-token codec

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_limits_are_consistent() {
        let defs = get_default_settings();
        assert_eq!(defs["recordingPreset"], "balanced");
        assert_eq!(defs["replaySeconds"], 90);
        assert_eq!(defs["fps"], 60);
        assert_eq!(defs["uiFont"], "Segoe UI");
        assert_eq!(defs["theme"], "default");

        let limits = get_setting_limits();
        assert_eq!(limits["replaySeconds"]["min"], LIMIT_REPLAY_SECONDS_MIN);
        assert_eq!(limits["replaySeconds"]["max"], LIMIT_REPLAY_SECONDS_MAX);
        assert_eq!(limits["fps"]["max"], LIMIT_FPS_MAX);
        assert_eq!(limits["micInputSensitivity"]["min"], -96);
    }

    #[test]
    fn normalize_coerces_legacy_and_validates_bounds() {
        let norm = normalize_checked(&json!({
            "codecPreference": "av1",
            "shareMode": "vcam",
            "fps": 500,
            "fpsNumerator": 500,
            "debugLoggingEnabled": true,
            "share_cover_text_color": "#aabbccff",
        }))
        .unwrap();
        assert_eq!(norm["codecPreference"], "h264");
        assert_eq!(norm["shareMode"], "projector");
        assert_eq!(norm["fps"], LIMIT_FPS_MAX);
        assert_eq!(norm["fpsNumerator"], LIMIT_FPS_MAX);
        assert_eq!(norm["developmentMode"], true);
        assert_eq!(norm["share_cover_text_color"], "#aabbcc");

        assert!(normalize_checked(&json!({ "replaySeconds": 2 })).is_err());
        assert!(normalize_checked(&json!({ "recordingPreset": "ultra" })).is_err());
        assert!(normalize_checked(&json!({ "clipDir": "relative\\path" })).is_err());
    }

    #[test]
    fn window_token_roundtrip_and_blocklist() {
        let tok = new_obs_window_token("Game: #1", "UnrealWindow", "Game.exe");
        assert_eq!(tok, "Game#3A #221:UnrealWindow:Game.exe");
        let parsed = convert_from_obs_window_token(&tok).unwrap().unwrap();
        assert_eq!(parsed["title"], "Game: #1");
        assert_eq!(parsed["exeName"], "Game.exe");
        assert_eq!(parsed["label"], "[Game.exe]: Game: #1");
        assert!(test_blocked_game_window_exe("obs64.exe"));
        assert!(test_blocked_game_window_exe("Discord.exe"));
        assert!(!test_blocked_game_window_exe("valorant.exe"));
        assert!(convert_from_obs_window_token("a:b:obs64.exe").is_err());
    }
}
