// replaykit_settings.json schema: defaults, per-field validation/coercion, normalization, read/write,
// icon helpers, auto-game-list window-token codec, and live OBS scene item helpers
use crate::config;
use crate::fonts;
use crate::locales;
use crate::log;
use crate::notifications;
use crate::obs_request::{self, ObsResult};
use crate::pipe_client;
use crate::settings::{
    bridge, displays, http as settings_http, input_overlay_layouts, obs_config, recording,
    scene_json, store, themes,
};
use crate::shared::{overlay_scene, windows_env};
use crate::shared_values::*;
use crate::state::{constants, state};
use crate::win32;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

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
fn invalid_setting(key: &str) -> String {
    locales::message("settings.settingValueNotValid", &[("name", key.to_string())])
}

fn setting_out_of_range(key: &str, min: f64, max: f64) -> String {
    let fmt = |v: f64| {
        if v.fract() == 0.0 {
            format!("{}", v as i64)
        } else {
            format!("{v}")
        }
    };
    locales::message(
        "settings.settingMustBeBetween",
        &[
            ("name", key.to_string()),
            ("min", fmt(min)),
            ("max", fmt(max)),
        ],
    )
}

fn scalar_to_string(token: &Value) -> String {
    match token {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => token.to_string(),
    }
}

pub fn get_bool_setting(data: &Map<String, Value>, key: &str, default_val: bool) -> Result<bool, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val);
    };
    if let Some(b) = token.as_bool() {
        return Ok(b);
    }
    if let Some(s) = token.as_str() {
        match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => return Ok(true),
            "false" | "0" | "no" | "off" => return Ok(false),
            _ => {}
        }
    }
    Err(invalid_setting(key))
}

pub fn get_int_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: i32,
    min: i32,
    max: i32,
) -> Result<i32, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val);
    };
    let parsed = match token {
        Value::Number(n) => n.as_i64().and_then(|v| i32::try_from(v).ok()),
        Value::String(s) => s.trim().parse::<i32>().ok(),
        _ => None,
    };
    let Some(n) = parsed else {
        return Err(invalid_setting(key));
    };
    if n < min || n > max {
        return Err(setting_out_of_range(key, min as f64, max as f64));
    }
    Ok(n)
}

pub fn get_float_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: f64,
    min: f64,
    max: f64,
) -> Result<f64, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val);
    };
    let parsed = match token {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let Some(n) = parsed else {
        return Err(invalid_setting(key));
    };
    if !n.is_finite() || n < min || n > max {
        return Err(setting_out_of_range(key, min, max));
    }
    Ok(n)
}

pub fn get_hex_color_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    let v = scalar_to_string(token).trim().to_ascii_lowercase();
    if v.len() == 7 && v.starts_with('#') && v[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(v)
    } else {
        Err(invalid_setting(key))
    }
}

pub fn get_enum_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
    allowed: &[&str],
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    let v = scalar_to_string(token).trim().to_string();
    if allowed.iter().any(|&a| a == v) {
        Ok(v)
    } else {
        Err(invalid_setting(key))
    }
}

fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20)
}

pub fn get_text_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
    max_len: usize,
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    if token.is_null() {
        return Ok(default_val.to_string());
    }
    let v = scalar_to_string(token).trim().to_string();
    if v.is_empty() {
        return Ok(default_val.to_string());
    }
    if v.chars().count() > max_len || has_control_char(&v) {
        return Err(invalid_setting(key));
    }
    Ok(v)
}

fn version_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+(?:\.\d+){0,3}$").unwrap())
}

pub fn get_version_marker_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    if token.is_null() {
        return Ok(default_val.to_string());
    }
    let v = scalar_to_string(token).trim().to_string();
    if v.is_empty() {
        return Ok(String::new());
    }
    if v.len() > 32 || !version_marker_re().is_match(&v) {
        return Err(invalid_setting(key));
    }
    Ok(v)
}

pub fn strip_wrapping_quotes(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        v[1..v.len() - 1].trim().to_string()
    } else {
        v.to_string()
    }
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(end_rel) = input[i + 1..].find('%')
            && end_rel > 0
        {
            let var = &input[i + 1..i + 1 + end_rel];
            if let Ok(val) = std::env::var(var) {
                out.push_str(&val);
                i += end_rel + 2;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_windows_rooted(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || path.starts_with("\\\\")
        || path.starts_with("//")
        || path.starts_with('\\')
        || path.starts_with('/')
}

fn clean_full_path(path: &str) -> String {
    let replaced = path.replace('/', "\\");
    let p = Path::new(&replaced);
    let mut parts: Vec<String> = Vec::new();
    let mut prefix = String::new();
    for comp in p.components() {
        match comp {
            std::path::Component::Prefix(pr) => {
                prefix = pr.as_os_str().to_string_lossy().to_string();
            }
            std::path::Component::RootDir => {
                prefix.push('\\');
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::Normal(s) => {
                parts.push(s.to_string_lossy().to_string());
            }
        }
    }
    if prefix.is_empty() {
        parts.join("\\")
    } else if parts.is_empty() {
        prefix
    } else {
        format!("{}{}", prefix, parts.join("\\"))
    }
}

pub fn resolve_clip_dir_setting(value: Option<&str>) -> Result<String, String> {
    let cleaned = strip_wrapping_quotes(value.unwrap_or(""));
    if cleaned.is_empty() {
        return Ok(String::new());
    }
    if cleaned.len() > 4096 {
        return Err(locales::message("settings.clipFolderPathIsTooLong", &[]));
    }
    let expanded = expand_env_vars(&cleaned);
    if !is_windows_rooted(&expanded) {
        return Err(locales::message("settings.clipFolderMustBeAnAbsolute", &[]));
    }
    Ok(clean_full_path(&expanded))
}

fn obs_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^OBS_KEY_[A-Z0-9_]{1,48}$").unwrap())
}

pub fn normalize_hotkey_combo(
    value: Option<&Value>,
    default_val: Value,
    setting_name: &str,
) -> Result<Value, String> {
    let Some(v) = value else {
        return Ok(default_val);
    };
    if v.is_null() {
        return Ok(default_val);
    }
    let Some(data) = v.as_object() else {
        return Ok(json!({}));
    };
    let key_raw = data.get("key").and_then(Value::as_str).unwrap_or("").trim();
    if key_raw.is_empty() {
        return Ok(json!({}));
    }
    if !obs_key_re().is_match(key_raw) {
        return Err(invalid_setting(setting_name));
    }
    let mut out = Map::new();
    out.insert("key".into(), Value::String(key_raw.to_string()));
    for &modifier in HOTKEY_MODIFIERS_ORDER {
        if data.contains_key(modifier) && get_bool_setting(data, modifier, false)? {
            out.insert(modifier.to_string(), Value::Bool(true));
        }
    }
    Ok(Value::Object(out))
}

pub fn normalize_clip_keybind(value: Option<&Value>) -> Result<Value, String> {
    normalize_hotkey_combo(value, json!({ "key": DEFAULT_CLIP_KEY }), "clipKeybind")
}

pub fn normalize_recording_keybind(value: Option<&Value>) -> Result<Value, String> {
    normalize_hotkey_combo(value, json!({}), "recordingKeybind")
}

pub fn normalize_open_clips_keybind(value: Option<&Value>) -> Result<Value, String> {
    let mut def = Map::new();
    def.insert(DEFAULT_OPEN_CLIPS_MODIFIER.to_string(), Value::Bool(true));
    def.insert("key".to_string(), Value::String(DEFAULT_OPEN_CLIPS_KEY.to_string()));
    normalize_hotkey_combo(value, Value::Object(def), "openClipsKeybind")
}

pub fn normalize_extra_keybind(value: Option<&Value>, setting_name: &str) -> Result<Value, String> {
    normalize_hotkey_combo(value, json!({}), setting_name)
}

fn capture_display_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(\\\\\?\\DISPLAY#[A-Za-z0-9&#_{}.\-]+|\\\\\.\\DISPLAY\d{1,2})$").unwrap()
    })
}

pub fn normalize_capture_display(value: Option<&Value>) -> String {
    let v = value.and_then(Value::as_str).unwrap_or("").trim();
    if v.is_empty() || v.len() > 260 || v.eq_ignore_ascii_case("primary") {
        return "primary".into();
    }
    if capture_display_re().is_match(v) {
        v.to_string()
    } else {
        "primary".into()
    }
}

pub fn capture_display_options(current: &str) -> Value {
    let active = displays::active();
    let primary = active.iter().find(|d| d.primary);
    let mut options = vec![json!({
        "value": "primary",
        "label": locales::message("common.primaryDisplay", &[]),
        "blurb": match primary {
            Some(p) => locales::message("settings.displayNowName", &[("name", p.name.clone())]),
            None => locales::message("settings.displayFollowsPrimary", &[]),
        },
    })];
    let mut current_listed = current == "primary";
    for d in &active {
        let label = if d.width > 0 {
            format!("{} ({}x{})", d.name, d.width, d.height)
        } else {
            d.name.clone()
        };
        let blurb = if d.primary {
            locales::message("settings.displayPrimary", &[])
        } else {
            String::new()
        };
        options.push(json!({ "value": d.id, "label": label, "blurb": blurb }));
        if d.id.eq_ignore_ascii_case(current) {
            current_listed = true;
        }
    }
    if !current_listed {
        options.push(json!({
            "value": current,
            "label": locales::message("settings.displayNotConnected", &[]),
            "blurb": locales::message("settings.displayShownAgain", &[]),
        }));
    }
    Value::Array(options)
}

pub fn sync_capture_display_from_obs(mut settings: Value) -> Value {
    let input = obs_request::invoke(
        "GetInputSettings",
        Some(&json!({ "inputName": OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME })),
        3000,
    );
    if !input.ok {
        return settings;
    }
    let wanted = normalize_capture_display(
        input
            .data
            .as_ref()
            .and_then(|d| d.get("inputSettings"))
            .and_then(|s| s.get(WANTED_MONITOR_KEY)),
    );
    if settings.get("captureDisplay").and_then(Value::as_str) == Some(wanted.as_str()) {
        return settings;
    }
    if let Some(obj) = settings.as_object_mut() {
        obj.insert("captureDisplay".into(), Value::String(wanted));
    }
    write_settings(&settings);
    settings
}

pub fn display_capture_method_settings() -> Value {
    if !windows_env::prefer_wgc() {
        return json!({});
    }
    let input = obs_request::invoke(
        "GetInputSettings",
        Some(&json!({ "inputName": OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME })),
        3000,
    );
    if !input.ok && input.code != 600 {
        return json!({});
    }
    let current = if input.ok {
        input
            .data
            .as_ref()
            .and_then(|d| d.get("inputSettings"))
            .and_then(Value::as_object)
    } else {
        None
    };
    match windows_env::display_capture_default(current) {
        Some(method) => json!({ windows_env::CAPTURE_METHOD_KEY: method }),
        None => json!({}),
    }
}

pub fn apply_capture_display_live(settings: &Value) -> Value {
    let wanted = settings
        .get("captureDisplay")
        .and_then(Value::as_str)
        .unwrap_or("primary");
    let active = displays::active();
    let chosen = if wanted == "primary" {
        active.iter().find(|d| d.primary)
    } else {
        active.iter().find(|d| d.id.eq_ignore_ascii_case(wanted))
    };
    let mut input_settings = Map::new();
    input_settings.insert(WANTED_MONITOR_KEY.into(), Value::String(wanted.to_string()));
    if let Some(c) = chosen {
        input_settings.insert("monitor_id".into(), Value::String(c.id.clone()));
    }
    let set = obs_request::invoke(
        "SetInputSettings",
        Some(&json!({
            "inputName": OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
            "inputSettings": Value::Object(input_settings),
            "overlay": true,
        })),
        3000,
    );
    if set.ok {
        json!({ "applied": ["Display Capture display"], "warnings": [] })
    } else if set.code == 600 {
        json!({ "applied": [], "warnings": [] })
    } else {
        json!({
            "applied": [],
            "warnings": [locales::message("settings.displayCaptureNotUpdatedError", &[("error", set.message)])],
        })
    }
}

pub fn normalize_mic_device_id(value: Option<&str>) -> String {
    let v = value.unwrap_or("").trim();
    if v.is_empty() || v.eq_ignore_ascii_case(bridge::MIC_DEFAULT_ID) {
        return bridge::MIC_DEFAULT_ID.into();
    }
    if bridge::is_valid_mic_id(v) {
        v.to_string()
    } else {
        bridge::MIC_DEFAULT_ID.into()
    }
}

pub fn normalize_overlay_position(value: Option<&Value>) -> Value {
    let mut result = Map::new();
    let Some(map) = value.and_then(Value::as_object) else {
        return Value::Object(result);
    };
    for style in ["input_overlay", "bongo_cat"] {
        let Some(at) = map.get(style).and_then(Value::as_object) else {
            continue;
        };
        let (Some(x), Some(y)) = (
            at.get("x").and_then(Value::as_f64),
            at.get("y").and_then(Value::as_f64),
        ) else {
            continue;
        };
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        if !(-1.0..=2.0).contains(&x) || !(-1.0..=2.0).contains(&y) {
            continue;
        }
        result.insert(style.into(), json!({ "x": x, "y": y }));
    }
    Value::Object(result)
}

pub fn normalize_screenshare_game_overrides(value: Option<&Value>) -> Result<Value, String> {
    let Some(val) = value else {
        return Ok(json!([]));
    };
    if val.is_null() {
        return Ok(json!([]));
    }
    if let Some(s) = val.as_str()
        && s.trim().is_empty()
    {
        return Ok(json!([]));
    }
    let items: Vec<&Value> = if val.is_string() {
        vec![val]
    } else if let Some(arr) = val.as_array() {
        arr.iter().collect()
    } else {
        return Err(invalid_setting("screenshareGameOverrides"));
    };
    if items.len() > SCREENSHARE_GAME_OVERRIDES_MAX {
        return Err(locales::message("settings.autoGameListIsFull", &[]));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if item.is_null() {
            continue;
        }
        let token = if let Some(s) = item.as_str() {
            s.to_string()
        } else if let Some(obj) = item.as_object() {
            obj.get("token")
                .or_else(|| obj.get("value"))
                .map(scalar_to_string)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let Some(entry) = convert_from_obs_window_token(&token)? else {
            return Err(locales::message("settings.invalidAutoGameListEntry", &[]));
        };
        let entry_token = entry
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !seen.insert(entry_token) {
            continue;
        }
        out.push(entry);
    }
    Ok(Value::Array(out))
}

pub fn normalize_share_cover_text(raw: Option<&Map<String, Value>>) -> Result<Value, String> {
    let mut text: Option<String> = raw
        .and_then(|m| m.get("share_cover_text"))
        .filter(|v| !v.is_null())
        .map(|v| scalar_to_string(v).trim().to_string());
    if let Some(ref t) = text
        && (t.chars().count() > LIMIT_SHARE_COVER_TEXT_MAX_LENGTH as usize || has_control_char(t))
    {
        return Err(invalid_setting("share_cover_text"));
    }
    if let Some(m) = raw
        && m.contains_key("share_cover_show_text")
        && !m["share_cover_show_text"].is_null()
    {
        if !get_bool_setting(m, "share_cover_show_text", true)? {
            return Ok(Value::String(String::new()));
        }
        if text.as_deref() == Some("") {
            text = None;
        }
    }
    Ok(match text {
        None => Value::Null,
        Some(s) => Value::String(s),
    })
}

pub fn get_alpha_color_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    if token.is_null() {
        return Ok(default_val.to_string());
    }
    let v = scalar_to_string(token).trim().to_ascii_lowercase();
    if v.is_empty() {
        return Ok(default_val.to_string());
    }
    if v.starts_with('#') && v[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        if v.len() == 7 {
            return Ok(v);
        }
        if v.len() == 9 {
            return Ok(if v.ends_with("ff") { v[..7].to_string() } else { v });
        }
    }
    Err(invalid_setting(key))
}

fn try_layout_number(token: Option<&Value>, min: f64, max: f64) -> Option<f64> {
    let v = token?.as_f64()?;
    if v.is_finite() && v >= min && v <= max {
        Some(v)
    } else {
        None
    }
}

pub fn normalize_share_cover_layout(value: Option<&Value>) -> Value {
    let mut result = default_share_cover_layout();
    let Some(map) = value.and_then(Value::as_object) else {
        return result;
    };
    for item in ["icon", "text"] {
        let Some(given) = map.get(item).and_then(Value::as_object) else {
            continue;
        };
        let Some(target) = result.get_mut(item).and_then(Value::as_object_mut) else {
            continue;
        };
        if let Some(x) = try_layout_number(
            given.get("x"),
            SHARE_COVER_LAYOUT_POSITION_MIN,
            SHARE_COVER_LAYOUT_POSITION_MAX,
        ) {
            target.insert("x".into(), json!((x * 100.0).round() / 100.0));
        }
        if let Some(y) = try_layout_number(
            given.get("y"),
            SHARE_COVER_LAYOUT_POSITION_MIN,
            SHARE_COVER_LAYOUT_POSITION_MAX,
        ) {
            target.insert("y".into(), json!((y * 100.0).round() / 100.0));
        }
        if let Some(sc) = try_layout_number(
            given.get("scale"),
            SHARE_COVER_LAYOUT_SCALE_MIN as f64,
            SHARE_COVER_LAYOUT_SCALE_MAX as f64,
        ) {
            target.insert("scale".into(), json!(sc.round() as i32));
        }
        if let Some(rot) = try_layout_number(
            given.get("rotation"),
            SHARE_COVER_LAYOUT_ROTATION_MIN as f64,
            SHARE_COVER_LAYOUT_ROTATION_MAX as f64,
        ) {
            target.insert("rotation".into(), json!(rot.round() as i32));
        }
    }
    result
}

pub fn normalize_theme(value: Option<&str>) -> String {
    let v = value.unwrap_or("").trim();
    if v.is_empty() || v == "default" {
        return "default".into();
    }
    if v == "custom" {
        return "custom".into();
    }
    if themes::is_preset(v) {
        return v.to_string();
    }
    if let Some(rest) = v.strip_prefix("user/")
        && let Some(name) = Path::new(rest).file_stem().and_then(|s| s.to_str())
        && !name.is_empty()
        && constants::user_themes_dir().join(format!("{name}.json")).is_file()
    {
        return format!("user/{name}");
    }
    "default".into()
}

pub fn normalize_theme_custom(raw: Option<&Value>, defaults: &Value) -> Value {
    let src = raw.and_then(Value::as_object);
    let mut out = Map::new();
    for k in ["bg", "panel", "field", "text", "accent", "border", "danger"] {
        let fb = defaults.get(k).and_then(Value::as_str).unwrap_or("#000000");
        let val = src.and_then(|m| m.get(k)).and_then(Value::as_str);
        out.insert(k.into(), Value::String(themes::clean_hex(val, fb)));
    }
    out.insert(
        "bar".into(),
        Value::String(themes::clean_optional_hex(
            src.and_then(|m| m.get("bar")).and_then(Value::as_str),
        )),
    );
    out.insert(
        "gradient".into(),
        Value::String(themes::clean_optional_hex(
            src.and_then(|m| m.get("gradient")).and_then(Value::as_str),
        )),
    );
    out.insert(
        "gradients".into(),
        src.and_then(|m| m.get("gradients"))
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    for legacy in [
        "gradientType",
        "gradientAngle",
        "gradientCenterX",
        "gradientCenterY",
        "gradientStops",
    ] {
        if let Some(v) = src.and_then(|m| m.get(legacy)) {
            out.insert(legacy.into(), v.clone());
        }
    }
    let dark = src
        .and_then(|m| m.get("dark"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| defaults.get("dark").and_then(Value::as_bool).unwrap_or(true));
    out.insert("dark".into(), Value::Bool(dark));
    if let Some(off) = src.and_then(|m| m.get("offsets")) {
        out.insert("offsets".into(), off.clone());
    }
    themes::from_custom(&Value::Object(out))
        .map(|t| t.to_seed_json())
        .unwrap_or_else(|| defaults.clone())
}

pub fn user_icon_id_to_path(id: &str) -> Option<PathBuf> {
    let rest = id.strip_prefix("user/")?;
    let name = Path::new(rest).file_name()?.to_str()?;
    if name.is_empty() || !name.to_ascii_lowercase().ends_with(".ico") {
        return None;
    }
    Some(constants::user_icons_dir().join(name))
}

pub fn test_usable_icon_file(path: &str) -> bool {
    if path.trim().is_empty() {
        return false;
    }
    let p = Path::new(path);
    if !p.is_file() {
        return false;
    }
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    APP_ICON_EXTS.contains(&ext.as_str())
}

pub fn normalize_app_icon(value: Option<&str>, custom_path: &str) -> String {
    let v = value.unwrap_or("").trim();
    if v.is_empty() || v == "default" {
        return "default".into();
    }
    if v == "custom" {
        return if test_usable_icon_file(custom_path) {
            "custom".into()
        } else {
            "default".into()
        };
    }
    if v.starts_with("user/") {
        if let Some(up) = user_icon_id_to_path(v)
            && up.is_file()
            && let Some(fname) = up.file_name().and_then(|s| s.to_str())
        {
            return format!("user/{fname}");
        }
        return "default".into();
    }
    let safe = Path::new(v).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if safe.eq_ignore_ascii_case("replaykit.ico") || safe != v {
        return "default".into();
    }
    let ext = Path::new(safe)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    if !APP_ICON_EXTS.contains(&ext.as_str()) {
        return "default".into();
    }
    if constants::app_icons_dir().join(safe).is_file() {
        safe.to_string()
    } else {
        "default".into()
    }
}

pub fn resolve_app_icon_path(norm: &Value) -> String {
    let id = norm.get("appIcon").and_then(Value::as_str).unwrap_or("default");
    if id == "default" {
        return String::new();
    }
    if id == "custom" {
        let custom = norm.get("appIconCustomPath").and_then(Value::as_str).unwrap_or("");
        return if test_usable_icon_file(custom) {
            custom.to_string()
        } else {
            String::new()
        };
    }
    if id.starts_with("user/") {
        return user_icon_id_to_path(id)
            .filter(|p| p.is_file())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
    }
    let safe = Path::new(id).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if safe.is_empty() {
        return String::new();
    }
    let p = constants::app_icons_dir().join(safe);
    if p.is_file() {
        p.to_string_lossy().to_string()
    } else {
        String::new()
    }
}

pub fn sanitize_icon_base_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().chars() {
        if c.is_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    let truncated: String = trimmed.chars().take(40).collect();
    if truncated.is_empty() { "icon".into() } else { truncated }
}

pub fn import_custom_icon(src_path: &str) -> Option<String> {
    if !test_usable_icon_file(src_path) {
        return None;
    }
    let dir = constants::user_icons_dir();
    if let Err(e) = fs::create_dir_all(&dir) {
        log::write(&format!("ImportCustomIcon: {e}"));
        return None;
    }
    let hash = match bridge::sha1_file_prefix8(Path::new(src_path)) {
        Ok(h) => h,
        Err(e) => {
            log::write(&format!("ImportCustomIcon: {e}"));
            return None;
        }
    };
    let stem = Path::new(src_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("icon");
    let name = format!("{}-{hash}.ico", sanitize_icon_base_name(stem));
    let dest = dir.join(&name);
    if !dest.is_file()
        && let Err(e) = win32::convert_image_to_ico(Path::new(src_path), &dest)
    {
        log::write(&format!("ImportCustomIcon: {e}"));
        return None;
    }
    Some(format!("user/{name}"))
}

pub fn set_app_icon_and_apply(id: &str) -> Value {
    store::with_gate(|| {
        let mut settings = normalize(&read_settings());
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("appIcon".into(), Value::String(id.to_string()));
        }
        settings = normalize(&settings);
        write_settings(&settings);
        settings_http::apply_app_icon_live(&settings)
    })
}

pub fn set_theme_and_apply(id: &str) -> bool {
    store::with_gate(|| {
        let mut settings = normalize(&read_settings());
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("theme".into(), Value::String(id.to_string()));
        }
        settings = normalize(&settings);
        write_settings(&settings);
        let _ = themes::apply_to_obs(&settings);
        true
    })
}

pub fn effective_replaykit_icon_path() -> Option<String> {
    let p = resolve_app_icon_path(&normalize(&read_settings()));
    if !p.is_empty() && Path::new(&p).is_file() {
        return Some(p);
    }
    let fallback = constants::obs_icon_path();
    if fallback.is_file() {
        Some(fallback.to_string_lossy().to_string())
    } else {
        None
    }
}

pub fn test_discord_screenshare_enabled(settings: &Value) -> bool {
    settings
        .get("discord_screenshare_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn is_share_audio_driver_installed() -> bool {
    windows_env::vb_cable_installed()
}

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
pub fn convert_to_obs_window_token_part(value: &str) -> String {
    value.replace('#', "#22").replace(':', "#3A")
}

pub fn convert_from_obs_window_token_part(value: &str) -> String {
    value.replace("#3A", ":").replace("#22", "#")
}

pub fn new_obs_window_token(title: &str, class_name: &str, exe_name: &str) -> String {
    format!(
        "{}:{}:{}",
        convert_to_obs_window_token_part(title),
        convert_to_obs_window_token_part(class_name),
        convert_to_obs_window_token_part(exe_name)
    )
}

pub fn get_window_label_from_token(token: &str) -> String {
    if token.trim().is_empty() {
        return locales::message("settings.savedGameWindow", &[]);
    }
    let parts: Vec<&str> = token.splitn(3, ':').collect();
    if parts.len() < 3 {
        return locales::message("settings.savedGameWindow", &[]);
    }
    let title = convert_from_obs_window_token_part(parts[0]);
    let exe = convert_from_obs_window_token_part(parts[2]);
    if title.trim().is_empty() {
        format!("[{exe}]")
    } else {
        format!("[{exe}]: {title}")
    }
}

pub fn test_blocked_game_window_exe(exe_name: &str) -> bool {
    let exe = exe_name.trim().to_ascii_lowercase();
    if exe.is_empty() {
        return true;
    }
    const BLOCKED: &[&str] = &[
        "applicationframehost.exe",
        "discord.exe",
        "discordcanary.exe",
        "discorddevelopment.exe",
        "discordptb.exe",
        "discordsystemhelper.exe",
        "explorer.exe",
        "lockapp.exe",
        "obs.exe",
        "obs32.exe",
        "obs64.exe",
        "searchapp.exe",
        "searchhost.exe",
        "shellexperiencehost.exe",
        "startmenuexperiencehost.exe",
        "systemsettings.exe",
        "textinputhost.exe",
        "time.exe",
        "video.ui.exe",
    ];
    BLOCKED.contains(&exe.as_str()) || exe == SHARE_WINDOW_EXE_NAME.to_ascii_lowercase()
}

fn exe_filename_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)^[^\\/:*?"<>|]+\.exe$"#).unwrap())
}

pub fn convert_from_obs_window_token(token: &str) -> Result<Option<Value>, String> {
    let raw = token.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.len() > 512 || has_control_char(raw) {
        return Err(locales::message("settings.invalidGameWindowToken", &[]));
    }
    let parts: Vec<&str> = raw.splitn(3, ':').collect();
    if parts.len() < 3 {
        return Err(locales::message("settings.invalidGameWindowToken", &[]));
    }
    let title = convert_from_obs_window_token_part(parts[0]).trim().to_string();
    let class_name = convert_from_obs_window_token_part(parts[1]).trim().to_string();
    let exe = convert_from_obs_window_token_part(parts[2]).trim().to_string();
    if title.chars().count() > GAME_WINDOW_TITLE_MAX
        || class_name.chars().count() > GAME_WINDOW_CLASS_MAX
        || exe.chars().count() > GAME_WINDOW_EXE_MAX
        || has_control_char(&title)
        || has_control_char(&class_name)
        || has_control_char(&exe)
    {
        return Err(locales::message("settings.invalidGameWindowToken", &[]));
    }
    if !exe_filename_re().is_match(&exe) {
        return Err(locales::message("settings.invalidGameWindowExecutable", &[]));
    }
    if test_blocked_game_window_exe(&exe) {
        return Err(locales::message("settings.thatApplicationCannotBeAddedTo", &[]));
    }
    let clean_token = new_obs_window_token(&title, &class_name, &exe);
    Ok(Some(json!({
        "token": clean_token,
        "value": clean_token,
        "label": get_window_label_from_token(&clean_token),
        "title": title,
        "className": class_name,
        "exeName": exe,
    })))
}

// live OBS helpers shared across recording, overlay_live and live_apply
pub fn obs_result_as_json(r: &ObsResult) -> Value {
    if r.ok {
        json!({ "ok": true })
    } else {
        json!({ "ok": false, "message": r.message })
    }
}

// memory cap for the replay buffer: a peak bitrate estimate per preset tier (720p for performance,
// 1080p for the others), raised in proportion to the pixel count of the output actually recorded,
// times the buffer length; a smaller output never lowers it below the tier estimate.
pub fn scaled_rb_size_mb(preset_name: &str, replay_seconds: i32, preset: &Value) -> f64 {
    let peak_mbps = match preset_name {
        "performance" => 8.0,
        "quality" => 32.0,
        _ => 20.0,
    };
    let ref_px = if preset_name == "performance" {
        1280.0 * 720.0
    } else {
        1920.0 * 1080.0
    };
    let out_w = preset
        .get("video")
        .and_then(|v| v.get("outputWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let out_h = preset
        .get("video")
        .and_then(|v| v.get("outputHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mb_per_sec = peak_mbps * (out_w * out_h / ref_px).max(1.0) * 1.5 / 8.0;
    (mb_per_sec * replay_seconds as f64).ceil().max(32.0)
}

fn output_name(request: &str) -> String {
    if request.contains("Record") {
        locales::message("settings.outputRecording", &[])
    } else if request.contains("VirtualCam") {
        locales::message("settings.outputVirtualCamera", &[])
    } else {
        locales::message("settings.outputReplayBuffer", &[])
    }
}

pub fn wait_obs_output_state(status_request: &str, desired_active: bool, timeout_ms: u64) -> Value {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1000));
    loop {
        let status = obs_request::invoke(status_request, None, 3000);
        if status.ok
            && let Some(active) = status
                .data
                .as_ref()
                .and_then(|d| d.get("outputActive"))
                .and_then(Value::as_bool)
            && active == desired_active
        {
            return json!({ "ok": true });
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let output = output_name(status_request);
    let warning = if desired_active {
        locales::message("settings.outputStartTimedOut", &[("output", output)])
    } else {
        locales::message("settings.outputStopTimedOut", &[("output", output)])
    };
    json!({ "ok": false, "warning": warning })
}

pub fn stop_obs_output_if_active(status_request: &str, stop_request: &str) -> Value {
    let status = obs_request::invoke(status_request, None, 3000);
    let active = status
        .data
        .as_ref()
        .and_then(|d| d.get("outputActive"))
        .and_then(Value::as_bool);
    let Some(is_active) = (if status.ok { active } else { None }) else {
        return json!({
            "ok": false,
            "wasActive": false,
            "warning": locales::message(
                "settings.outputReadStateFailed",
                &[("output", output_name(status_request)), ("error", status.message)],
            ),
        });
    };
    if !is_active {
        return json!({ "ok": true, "wasActive": false });
    }
    let stop = obs_request::invoke(stop_request, None, 8000);
    if !stop.ok {
        return json!({
            "ok": false,
            "wasActive": true,
            "warning": locales::message(
                "settings.outputStopFailed",
                &[("output", output_name(status_request)), ("error", stop.message)],
            ),
        });
    }
    let wait = wait_obs_output_state(status_request, false, 8000);
    if wait.get("ok").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": false, "wasActive": true, "warning": wait["warning"] });
    }
    json!({ "ok": true, "wasActive": true })
}

pub fn start_obs_output_if_needed(st: &Value, start_request: &str) -> Value {
    if st.get("wasActive").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": true });
    }
    let _ = pipe_client::release_obs_outputs_and_wait(1500);
    let start = obs_request::invoke(start_request, None, 8000);
    if !start.ok {
        return json!({
            "ok": false,
            "warning": locales::message(
                "settings.outputRestartFailed",
                &[("output", output_name(start_request)), ("error", start.message)],
            ),
        });
    }
    let status_req = match start_request {
        "StartRecord" => "GetRecordStatus",
        "StartReplayBuffer" => "GetReplayBufferStatus",
        "StartVirtualCam" => "GetVirtualCamStatus",
        _ => "",
    };
    if !status_req.is_empty() {
        let wait = wait_obs_output_state(status_req, true, 8000);
        if wait.get("ok").and_then(Value::as_bool) != Some(true) {
            return json!({ "ok": false, "warning": wait["warning"] });
        }
    }
    json!({ "ok": true })
}

pub fn set_video_settings_live(preset: &Value) -> ObsResult {
    obs_request::invoke("SetVideoSettings", preset.get("video"), 5000)
}

pub fn set_fractional_fps_profile(preset: &Value, warnings: &mut Vec<String>) {
    let num = preset
        .get("video")
        .and_then(|v| v.get("fpsNumerator"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let den = preset
        .get("video")
        .and_then(|v| v.get("fpsDenominator"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if num < 1 || den < 1 {
        warnings.push(locales::message("settings.obsVideoSettingsWereAppliedBut", &[]));
        return;
    }
    for (k, v) in [
        ("FPSType", "2".to_string()),
        ("FPSNum", num.to_string()),
        ("FPSDen", den.to_string()),
    ] {
        let res = obs_config::set_obs_profile_parameter_safe("Video", k, &v);
        if !res.ok {
            warnings.push(locales::message(
                "settings.obsDidNotAcceptVideoUpdate",
                &[("update", k.to_string()), ("error", res.message)],
            ));
        }
    }
}

pub fn set_replay_buffer_output_live(settings: &Value, preset: &Value) -> ObsResult {
    let existing = obs_request::invoke(
        "GetOutputSettings",
        Some(&json!({ "outputName": REPLAY_BUFFER_OUTPUT_NAME })),
        3000,
    );
    let mut output_settings = if existing.ok
        && let Some(obj) = existing
            .data
            .as_ref()
            .and_then(|d| d.get("outputSettings"))
            .and_then(Value::as_object)
    {
        obj.clone()
    } else {
        Map::new()
    };
    let clip_dir = settings
        .get("clipDir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| config::get_default_clip_dir().to_string_lossy().to_string());
    let secs = settings.get("replaySeconds").and_then(Value::as_i64).unwrap_or(0) as i32;
    let preset_name = settings.get("recordingPreset").and_then(Value::as_str).unwrap_or("");
    output_settings.insert("max_time_sec".into(), json!(secs));
    output_settings.insert("max_size_mb".into(), json!(scaled_rb_size_mb(preset_name, secs, preset)));
    output_settings.insert("directory".into(), Value::String(clip_dir.clone()));
    output_settings.insert("path".into(), Value::String(clip_dir));

    obs_request::invoke(
        "SetOutputSettings",
        Some(&json!({
            "outputName": REPLAY_BUFFER_OUTPUT_NAME,
            "outputSettings": Value::Object(output_settings),
        })),
        5000,
    )
}

pub fn get_scene_name() -> Value {
    let scenes = obs_request::invoke("GetSceneList", None, 3000);
    if !scenes.ok {
        return json!({ "ok": false, "message": scenes.message });
    }
    if let Some(cur) = scenes
        .data
        .as_ref()
        .and_then(|d| d.get("currentProgramSceneName"))
        .and_then(Value::as_str)
        && !cur.is_empty()
    {
        return json!({ "ok": true, "name": cur });
    }
    if let Some(first) = scenes
        .data
        .as_ref()
        .and_then(|d| d.get("scenes"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|s| s.get("sceneName"))
        .and_then(Value::as_str)
    {
        return json!({ "ok": true, "name": first });
    }
    json!({ "ok": false, "message": locales::message("settings.noObsSceneIsAvailable", &[]) })
}

pub fn get_scene_items(scene_name: &str) -> Value {
    let r = obs_request::invoke(
        "GetSceneItemList",
        Some(&json!({ "sceneName": scene_name })),
        3000,
    );
    if !r.ok {
        return json!({ "ok": false, "message": r.message, "items": [] });
    }
    let items = r
        .data
        .as_ref()
        .and_then(|d| d.get("sceneItems"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({ "ok": true, "items": Value::Array(items) })
}

pub fn find_scene_item(items: Option<&[Value]>, source_name: &str) -> Option<Value> {
    items?.iter().find_map(|item| {
        if item.get("sourceName").and_then(Value::as_str) == Some(source_name) {
            Some(item.clone())
        } else {
            None
        }
    })
}

pub fn set_scene_item_enabled(scene_name: &str, item: Option<&Value>, enabled: bool) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "SetSceneItemEnabled",
        Some(&json!({
            "sceneName": scene_name,
            "sceneItemId": id,
            "sceneItemEnabled": enabled,
        })),
        3000,
    );
    obs_result_as_json(&r)
}

// removes the scene-item reference, not the source; used to drop duplicate top-level overlay items
// while keeping the source alive because the overlay group still references it.
pub fn remove_scene_item(scene_name: &str, item: Option<&Value>) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "RemoveSceneItem",
        Some(&json!({
            "sceneName": scene_name,
            "sceneItemId": id,
        })),
        3000,
    );
    obs_result_as_json(&r)
}

pub fn get_settable_scene_item_transform(transform: Option<&Map<String, Value>>) -> Value {
    let mut out = Map::new();
    let Some(t) = transform else {
        return Value::Object(out);
    };
    for &key in SETTABLE_TRANSFORM_KEYS {
        if let Some(v) = t.get(key)
            && !v.is_null()
        {
            out.insert(key.to_string(), v.clone());
        }
    }
    for key in ["boundsWidth", "boundsHeight"] {
        if let Some(v) = t.get(key)
            && v.as_f64().is_some_and(|n| n > 0.0)
        {
            out.insert(key.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

pub fn set_scene_item_transform(
    scene_name: &str,
    item: Option<&Value>,
    transform: &Map<String, Value>,
) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "SetSceneItemTransform",
        Some(&json!({
            "sceneName": scene_name,
            "sceneItemId": id,
            "sceneItemTransform": get_settable_scene_item_transform(Some(transform)),
        })),
        3000,
    );
    obs_result_as_json(&r)
}

pub fn get_scene_item_transform_live(scene_name: &str, item: Option<&Value>) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true, "transform": Value::Null });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "GetSceneItemTransform",
        Some(&json!({
            "sceneName": scene_name,
            "sceneItemId": id,
        })),
        3000,
    );
    if !r.ok {
        return json!({ "ok": false, "message": r.message, "transform": Value::Null });
    }
    let transform = r
        .data
        .as_ref()
        .and_then(|d| d.get("sceneItemTransform").or(Some(d)))
        .cloned()
        .unwrap_or(Value::Null);
    json!({ "ok": true, "skipped": false, "transform": transform })
}

pub fn overlay_item_name_for_style(style: &str) -> Option<&'static str> {
    match style {
        "bongo_cat" => Some(OVERLAY_SCENE_BONGO_SOURCE_NAME),
        "input_overlay" => Some(OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME),
        _ => None,
    }
}

pub fn get_double_value(obj: Option<&Value>, key: &str, def: f64) -> f64 {
    obj.and_then(|o| o.get(key))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(def)
}

pub fn get_canvas_size_live() -> (f64, f64) {
    let mut w = 0.0;
    let mut h = 0.0;
    let r = obs_request::invoke("GetVideoSettings", None, 3000);
    if r.ok {
        w = get_double_value(r.data.as_ref(), "baseWidth", 0.0);
        h = get_double_value(r.data.as_ref(), "baseHeight", 0.0);
    }
    if w <= 0.0 || h <= 0.0 {
        w = OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH as f64;
        h = OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT as f64;
    }
    (w, h)
}

pub fn resolve_overlay_item_live() -> Option<(String, String, Value)> {
    let settings = read_settings();
    let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("").to_string();
    let item_name = overlay_item_name_for_style(&style)?;
    let scene = get_scene_name();
    if scene.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let scene_name = scene.get("name").and_then(Value::as_str)?.to_string();
    let items = get_scene_items(&scene_name);
    let item = find_scene_item(items.get("items").and_then(Value::as_array).map(Vec::as_slice), item_name)?;
    Some((scene_name, style, item))
}

// the overlay's live rect as canvas fractions; the in-page projector seeds and polls this so it
// tracks wherever the item actually sits, including drags done in OBS itself.
pub fn get_overlay_position_live() -> Value {
    // canvas size rides along even when the item cannot be resolved (overlay off, scene not built yet)
    let (cw_init, ch_init) = get_canvas_size_live();
    let miss = json!({
        "ok": true,
        "available": false,
        "canvasWidth": cw_init,
        "canvasHeight": ch_init,
    });
    let Some((scene_name, style, item)) = resolve_overlay_item_live() else {
        return miss;
    };
    let cur = get_scene_item_transform_live(&scene_name, Some(&item));
    let Some(t) = cur.get("transform").and_then(Value::as_object) else {
        return miss;
    };
    if cur.get("ok").and_then(Value::as_bool) != Some(true) {
        return miss;
    }
    let (cw, ch) = get_canvas_size_live();
    let (x, y, w, h) = overlay_scene::rotation_rectangle(t, 0.0, 0.0);
    let settings = read_settings();
    json!({
        "ok": true,
        "available": true,
        "x": if cw > 0.0 { x / cw } else { 0.0 },
        "y": if ch > 0.0 { y / ch } else { 0.0 },
        "w": if cw > 0.0 { w / cw } else { 0.0 },
        "h": if ch > 0.0 { h / ch } else { 0.0 },
        "canvasWidth": cw,
        "canvasHeight": ch,
        "style": style,
        "scalePct": scene_json::overlay_scale_factor(Some(&settings)) * 100.0,
        "rotation": t.get("rotation").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

// which side of an axis stays put when an overlay is resized in place: -1 near edge, 1 far edge, 0 center.
// an edge touching the canvas edge wins so bottom-left bongo cat stays flush however tall it gets;
// otherwise an item in an outer third keeps to that side.
pub fn scale_anchor(start: f64, size: f64, canvas: f64) -> i32 {
    if canvas <= 0.0 || size <= 0.0 {
        return 0;
    }
    if start <= 1.0 {
        return -1;
    }
    if start + size >= canvas - 1.0 {
        return 1;
    }
    let center = start + size / 2.0;
    if center <= canvas / 3.0 {
        return -1;
    }
    if center >= canvas * 2.0 / 3.0 {
        return 1;
    }
    0
}

pub fn get_scaled_transform_from_current(
    transform: &Map<String, Value>,
    mut scale_ratio: f64,
    preset: Option<&Value>,
) -> Map<String, Value> {
    if scale_ratio <= 0.0 {
        scale_ratio = 1.0;
    }
    let (left, top, width, height) = overlay_scene::rotation_rectangle(transform, 0.0, 0.0);
    let next_width = width * scale_ratio;
    let next_height = height * scale_ratio;
    let canvas_w = preset
        .and_then(|p| p.get("video"))
        .and_then(|v| v.get("baseWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let canvas_h = preset
        .and_then(|p| p.get("video"))
        .and_then(|v| v.get("baseHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let moved = |start: f64, size: f64, next: f64, canvas: f64| -> f64 {
        let anchor = scale_anchor(start, size, canvas);
        if anchor < 0 {
            start
        } else if anchor > 0 {
            start + size - next
        } else {
            start + (size - next) / 2.0
        }
    };
    let next_left = moved(left, width, next_width, canvas_w);
    let next_top = moved(top, height, next_height, canvas_h);
    overlay_scene::resize_transform(transform, scale_ratio, next_left, next_top)
}

pub fn set_scene_item_scaled_from_current(
    scene_name: &str,
    item: Option<&Value>,
    scale_ratio: f64,
    preset: Option<&Value>,
) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let current = get_scene_item_transform_live(scene_name, Some(item));
    if current.get("ok").and_then(Value::as_bool) != Some(true) {
        return current;
    }
    let Some(t) = current.get("transform").and_then(Value::as_object) else {
        return json!({ "ok": false, "message": "Missing transform" });
    };
    let next = get_scaled_transform_from_current(t, scale_ratio, preset);
    set_scene_item_transform(scene_name, Some(item), &next)
}

// finds the named input as a scene item, or creates it if missing -- CreateInput can fail if a
// same-named input already exists outside this scene (OBS inputs are global), so the fallback path
// updates settings and attaches a scene item to the existing input instead of failing.
pub fn ensure_input_scene_item(
    scene_name: &str,
    name: &str,
    kind: &str,
    input_settings: &Value,
    enabled: bool,
) -> Value {
    let items = get_scene_items(scene_name);
    if items.get("ok").and_then(Value::as_bool) != Some(true) {
        return items;
    }
    if let Some(item) = find_scene_item(
        items.get("items").and_then(Value::as_array).map(Vec::as_slice),
        name,
    ) {
        let sr = obs_request::invoke(
            "SetInputSettings",
            Some(&json!({ "inputName": name, "inputSettings": input_settings, "overlay": true })),
            3000,
        );
        if !sr.ok {
            return obs_result_as_json(&sr);
        }
        let er = set_scene_item_enabled(scene_name, Some(&item), enabled);
        if er.get("ok").and_then(Value::as_bool) != Some(true) {
            return er;
        }
        return json!({ "ok": true, "item": item });
    }

    let created = obs_request::invoke(
        "CreateInput",
        Some(&json!({
            "sceneName": scene_name,
            "inputName": name,
            "inputKind": kind,
            "inputSettings": input_settings,
            "sceneItemEnabled": enabled,
        })),
        5000,
    );
    if !created.ok {
        let sr = obs_request::invoke(
            "SetInputSettings",
            Some(&json!({ "inputName": name, "inputSettings": input_settings, "overlay": true })),
            3000,
        );
        if !sr.ok {
            return obs_result_as_json(&created);
        }
        let si = obs_request::invoke(
            "CreateSceneItem",
            Some(&json!({ "sceneName": scene_name, "sourceName": name, "sceneItemEnabled": enabled })),
            5000,
        );
        if !si.ok {
            return obs_result_as_json(&created);
        }
        let id = si.data.as_ref().and_then(|d| d.get("sceneItemId")).and_then(Value::as_i64).unwrap_or(0);
        return json!({ "ok": true, "item": { "sceneItemId": id, "sourceName": name } });
    }
    let id = created
        .data
        .as_ref()
        .and_then(|d| d.get("sceneItemId"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    json!({ "ok": true, "item": { "sceneItemId": id, "sourceName": name } })
}

pub fn get_scene_item_index_value(scene_name: &str, item: Option<&Value>) -> Value {
    let Some(item) = item else {
        return json!({ "ok": false, "message": locales::message("settings.sceneItemIsMissing", &[]), "index": -1 });
    };
    if let Some(idx) = item.get("sceneItemIndex").and_then(Value::as_i64) {
        return json!({ "ok": true, "index": idx });
    }
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "GetSceneItemIndex",
        Some(&json!({ "sceneName": scene_name, "sceneItemId": id })),
        3000,
    );
    if !r.ok {
        return json!({ "ok": false, "message": r.message, "index": -1 });
    }
    let idx = r.data.as_ref().and_then(|d| d.get("sceneItemIndex")).and_then(Value::as_i64).unwrap_or(-1);
    json!({ "ok": true, "index": idx })
}

pub fn set_scene_item_index(scene_name: &str, item: Option<&Value>, index: i64) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "SetSceneItemIndex",
        Some(&json!({ "sceneName": scene_name, "sceneItemId": id, "sceneItemIndex": index.max(0) })),
        3000,
    );
    obs_result_as_json(&r)
}

// keeps Window Capture positioned directly after Display Capture in scene-item order,
// so it paints on top when both happen to be enabled during a capture-mode switch.
pub fn set_window_capture_scene_order(scene_name: &str, items: Option<&[Value]>) -> Value {
    let Some(window) = find_scene_item(items, OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME) else {
        return json!({ "ok": true, "skipped": true });
    };
    let Some(display) = find_scene_item(items, OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME) else {
        return json!({ "ok": true, "skipped": true });
    };
    let disp_idx = get_scene_item_index_value(scene_name, Some(&display));
    if disp_idx.get("ok").and_then(Value::as_bool) != Some(true) {
        return disp_idx;
    }
    let win_idx = get_scene_item_index_value(scene_name, Some(&window));
    if win_idx.get("ok").and_then(Value::as_bool) != Some(true) {
        return win_idx;
    }
    let target = (disp_idx["index"].as_i64().unwrap_or(0) + 1).max(0);
    if win_idx["index"].as_i64().unwrap_or(-1) == target {
        return json!({ "ok": true, "skipped": true });
    }
    set_scene_item_index(scene_name, Some(&window), target)
}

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
