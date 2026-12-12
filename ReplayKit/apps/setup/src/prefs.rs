// persisted user preferences for OBS ReplayKit. the json property names are a contract with existing prefs.json files and the helpers runtime settings -- keep them snake_case
use crate::audio;
use crate::config;
use crate::keybind;
use replaykit_shared::state_layout;
use replaykit_shared::values::*;
use replaykit_shared::windows_env;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

pub const ALLOWED_SHARE_MODES: &[&str] = &["projector", "virtual_camera_legacy", "vcam", "screenshare"];
pub const ALLOWED_DISCORD_OUTPUT_MODES: &[&str] = &["projector", "virtual_camera_legacy"];
// av1 is deliberately not offered since most iphones and plenty of android devices have no av1 decoder at all, and unlike a container-tag issue theres no fix for missing silicon.
pub const ALLOWED_CODEC_PREFERENCES: &[&str] = &["h264", "h265"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preferences {
    pub recording_preset: String,
    pub input_overlay_enabled: bool,
    pub bongo_mode: String,
    pub overlay_style: String,
    pub overlay_opacity: i32,
    pub overlay_scale: i32,
    pub overlay_rotation: i32,
    pub overlay_flip_h: bool,
    pub overlay_position: Map<String, Value>,
    pub overlay_hue_shift: f64,
    pub overlay_color_multiply: String,
    pub overlay_color_add: String,
    pub microphone_device_id: String,
    pub microphone_name: String,
    pub replay_buffer_seconds: i32,
    pub recording_path: String,
    pub clip_keybind: Map<String, Value>,
    pub recording_keybind: Map<String, Value>,
    pub codec_preference: String,
    pub compression_mode: String,
    pub obs_startup_enabled: bool,
    pub disable_obs_close_warning: bool,
    pub close_to_tray: bool,
    pub allow_sleep_while_active: bool,
    pub pin_obs_tray_icon: bool,
    pub clip_notification_enabled: bool,
    pub recording_notification_enabled: bool,
    pub debug_logging_enabled: bool,
    pub clip_sound_volume: i32,
    pub recording_sound_volume: i32,
    pub share_mode: String,
    pub discord_screenshare_enabled: bool,
    pub discord_output_mode: String,
    pub discord_projector_enabled: bool,
    pub discord_projector_width: i32,
    pub discord_projector_height: i32,
    pub discord_projector_visible_pixels: i32,
    pub discord_projector_monitor_index: i32,
    pub discord_projector_edge: String,
    pub discord_projector_title_hint: String,
    pub discord_projector_hide_taskbar: bool,
    pub screenshare_capture_mode: String,
    pub screenshare_game_window: String,
    pub screenshare_game_overrides: Vec<HashMap<String, String>>,
    pub screenshare_auto_game_keep_focused: bool,
    pub motion_blur_enabled: bool,
    pub motion_blur_strength: f64,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            recording_preset: DEFAULT_RECORDING_PRESET.into(),
            input_overlay_enabled: DEFAULT_OVERLAY_STYLE != "off",
            bongo_mode: DEFAULT_BONGO_MODE.into(),
            overlay_style: DEFAULT_OVERLAY_STYLE.into(),
            overlay_opacity: DEFAULT_OVERLAY_OPACITY,
            overlay_scale: DEFAULT_OVERLAY_SCALE,
            overlay_rotation: DEFAULT_OVERLAY_ROTATION,
            overlay_flip_h: DEFAULT_OVERLAY_FLIP_H,
            overlay_position: Map::new(),
            overlay_hue_shift: DEFAULT_OVERLAY_HUE_SHIFT as f64,
            overlay_color_multiply: DEFAULT_OVERLAY_COLOR_MULTIPLY.into(),
            overlay_color_add: DEFAULT_OVERLAY_COLOR_ADD.into(),
            microphone_device_id: audio::DEFAULT_DEVICE_ID.into(),
            microphone_name: audio::DEFAULT_DEVICE_NAME.into(),
            replay_buffer_seconds: DEFAULT_REPLAY_SECONDS,
            recording_path: default_recording_path(),
            clip_keybind: keybind::default_combo(),
            recording_keybind: Map::new(),
            codec_preference: DEFAULT_CODEC_PREFERENCE.into(),
            compression_mode: DEFAULT_COMPRESSION_MODE.into(),
            obs_startup_enabled: DEFAULT_OBS_STARTUP_ENABLED,
            disable_obs_close_warning: DEFAULT_DISABLE_OBS_CLOSE_WARNING,
            close_to_tray: DEFAULT_CLOSE_TO_TRAY,
            allow_sleep_while_active: DEFAULT_ALLOW_SLEEP_WHILE_ACTIVE,
            pin_obs_tray_icon: DEFAULT_PIN_OBS_TRAY_ICON,
            clip_notification_enabled: DEFAULT_CLIP_NOTIFICATION_ENABLED,
            recording_notification_enabled: DEFAULT_RECORDING_NOTIFICATION_ENABLED,
            debug_logging_enabled: DEFAULT_DEBUG_LOGGING_ENABLED,
            clip_sound_volume: DEFAULT_CLIP_SOUND_VOLUME,
            recording_sound_volume: DEFAULT_RECORDING_SOUND_VOLUME,
            share_mode: DEFAULT_SHARE_MODE.into(),
            discord_screenshare_enabled: DEFAULT_DISCORD_SCREENSHARE_ENABLED,
            discord_output_mode: DEFAULT_DISCORD_OUTPUT_MODE.into(),
            discord_projector_enabled: DEFAULT_DISCORD_PROJECTOR_ENABLED,
            discord_projector_width: DEFAULT_DISCORD_PROJECTOR_WIDTH,
            discord_projector_height: DEFAULT_DISCORD_PROJECTOR_HEIGHT,
            discord_projector_visible_pixels: DEFAULT_DISCORD_PROJECTOR_VISIBLE_PIXELS,
            discord_projector_monitor_index: DEFAULT_DISCORD_PROJECTOR_MONITOR_INDEX,
            discord_projector_edge: DEFAULT_DISCORD_PROJECTOR_EDGE.into(),
            discord_projector_title_hint: DEFAULT_DISCORD_PROJECTOR_TITLE_HINT.into(),
            discord_projector_hide_taskbar: DEFAULT_DISCORD_PROJECTOR_HIDE_TASKBAR,
            screenshare_capture_mode: DEFAULT_SCREENSHARE_CAPTURE_MODE.into(),
            screenshare_game_window: DEFAULT_SCREENSHARE_GAME_WINDOW.into(),
            screenshare_game_overrides: Vec::new(),
            screenshare_auto_game_keep_focused: DEFAULT_SCREENSHARE_AUTO_GAME_KEEP_FOCUSED,
            motion_blur_enabled: DEFAULT_MOTION_BLUR_ENABLED,
            motion_blur_strength: DEFAULT_MOTION_BLUR_STRENGTH,
        }
    }
}

impl Preferences {
    // written as bom-less utf-8 atomically, which is what every reader of this file expects
    pub fn save(&self) -> std::io::Result<()> {
        let dir = prefs_dir();
        fs::create_dir_all(&dir)?;
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        replaykit_shared::win32_common::write_file_atomic(&prefs_file(), text.as_bytes())
    }
}

pub fn prefs_dir() -> PathBuf {
    config::get().bundle_root.clone()
}

pub fn prefs_file() -> PathBuf {
    prefs_dir().join("prefs.json")
}

pub fn setup_cache_prefs_file() -> PathBuf {
    config::get().replaykit_setup_cache.join("prefs.json")
}

// the settings file of the helper: in user-data, or in an older place while an install from before that move has not been migrated yet (state_layout::resolve)
pub fn runtime_settings_file() -> PathBuf {
    state_layout::resolve(config::replaykit_config(), STATE_LAYOUT_SETTINGS_FILE)
}

// the windows Videos known folder forward-slashed, where obs itself defaults its recording path, so nothing has to fight obs to keep them aligned.
pub fn default_recording_path() -> String {
    windows_env::default_clip_dir()
        .to_string_lossy()
        .replace('\\', "/")
}

// fall back to the default combo on anything malformed so a corrupted prefs file never blocks startup.
fn coerce_keybind(value: Option<&Value>) -> Map<String, Value> {
    if let Some(map) = value.and_then(Value::as_object) {
        if map.is_empty() {
            return map.clone();
        }
        if map.get("key").and_then(Value::as_str).is_some() {
            return map.clone();
        }
    }
    keybind::default_combo()
}

// recording hotkeys default to none; malformed values stay disabled.
fn coerce_optional_keybind(value: Option<&Value>) -> Map<String, Value> {
    if let Some(map) = value.and_then(Value::as_object) {
        if map.is_empty() {
            return map.clone();
        }
        if map.get("key").and_then(Value::as_str).is_some() {
            return map.clone();
        }
    }
    Map::new()
}

fn coerce_bool(value: Option<&Value>, default: bool) -> bool {
    value.and_then(Value::as_bool).unwrap_or(default)
}

fn try_to_i32(value: Option<&Value>) -> Option<i32> {
    let v = value?;
    if let Some(i) = v.as_i64() {
        return i32::try_from(i).ok();
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
    {
        let r = f.round();
        if r >= i32::MIN as f64 && r <= i32::MAX as f64 {
            return Some(r as i32);
        }
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i32>().ok();
    }
    None
}

fn try_to_f64(value: Option<&Value>) -> Option<f64> {
    let v = value?;
    if let Some(f) = v.as_f64() {
        return Some(f);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<f64>().ok();
    }
    None
}

fn coerce_int_range(value: Option<&Value>, default: i32, minimum: i32, maximum: i32) -> i32 {
    match try_to_i32(value) {
        Some(n) => n.clamp(minimum, maximum),
        None => default,
    }
}

fn coerce_float_range(value: Option<&Value>, default: f64, minimum: f64, maximum: f64) -> f64 {
    match try_to_f64(value) {
        Some(n) if n.is_finite() => n.clamp(minimum, maximum),
        _ => default,
    }
}

fn coerce_hex_color(value: Option<&Value>, default: &str) -> String {
    let text = value
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if text.len() == 7 && text.starts_with('#') && text[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        text
    } else {
        default.to_string()
    }
}

fn coerce_overlay_position(value: Option<&Value>) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(map) = value.and_then(Value::as_object) else {
        return result;
    };
    for style in ["input_overlay", "bongo_cat"] {
        let Some(point) = map.get(style).and_then(Value::as_object) else {
            continue;
        };
        let (Some(x), Some(y)) = (try_to_f64(point.get("x")), try_to_f64(point.get("y"))) else {
            continue;
        };
        if !x.is_finite()
            || !y.is_finite()
            || !(LIMIT_OVERLAY_POSITION_MIN..=LIMIT_OVERLAY_POSITION_MAX).contains(&x)
            || !(LIMIT_OVERLAY_POSITION_MIN..=LIMIT_OVERLAY_POSITION_MAX).contains(&y)
        {
            continue;
        }
        result.insert(style.into(), json!({ "x": x, "y": y }));
    }
    result
}

fn value_as_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn clean_override_text(value: Option<&Value>, max_length: usize) -> String {
    let text = value_as_string(value).trim().to_string();
    if text.is_empty() || text.chars().count() > max_length || text.chars().any(|c| (c as u32) < 32) {
        return String::new();
    }
    text
}

fn coerce_game_overrides(value: Option<&Value>) -> Vec<HashMap<String, String>> {
    let mut result = Vec::new();
    let Some(items) = value.and_then(Value::as_array) else {
        return result;
    };
    let mut seen = HashSet::new();
    for item in items.iter().take(LIMIT_SCREENSHARE_GAME_OVERRIDES_MAX) {
        let Some(map) = item.as_object() else { continue };
        let token_src = map
            .get("token")
            .filter(|v| !v.is_null() && !value_as_string(Some(v)).is_empty())
            .or_else(|| map.get("value"));
        let token = clean_override_text(token_src, LIMIT_SCREENSHARE_GAME_WINDOW_MAX_LENGTH as usize);
        let exe_name = clean_override_text(map.get("exeName"), LIMIT_GAME_WINDOW_EXE_MAX);
        if token.is_empty()
            || exe_name.is_empty()
            || !exe_name.to_ascii_lowercase().ends_with(".exe")
            || BLOCKED_GAME_WINDOW_EXES
                .iter()
                .any(|b| b.eq_ignore_ascii_case(&exe_name))
        {
            continue;
        }
        if !seen.insert(token.clone()) {
            continue;
        }
        let label = clean_override_text(map.get("label"), LIMIT_GAME_WINDOW_LABEL_MAX);
        let mut entry = HashMap::new();
        entry.insert("token".into(), token.clone());
        entry.insert("value".into(), token);
        entry.insert(
            "label".into(),
            if !label.is_empty() { label } else { format!("[{exe_name}]") },
        );
        entry.insert("exeName".into(), exe_name);
        let title = clean_override_text(map.get("title"), LIMIT_GAME_WINDOW_TITLE_MAX);
        let class_name = clean_override_text(map.get("className"), LIMIT_GAME_WINDOW_CLASS_MAX);
        if !title.is_empty() {
            entry.insert("title".into(), title);
        }
        if !class_name.is_empty() {
            entry.insert("className".into(), class_name);
        }
        result.push(entry);
    }
    result
}

// maps the settings file of the helper onto Preferences field names.
const RUNTIME_KEY_MAP: &[(&str, &str)] = &[
    ("recordingPreset", "recording_preset"),
    ("compressionMode", "compression_mode"),
    ("codecPreference", "codec_preference"),
    ("replaySeconds", "replay_buffer_seconds"),
    ("overlayStyle", "overlay_style"),
    ("bongoMode", "bongo_mode"),
    ("overlayOpacity", "overlay_opacity"),
    ("overlayScale", "overlay_scale"),
    ("overlayRotation", "overlay_rotation"),
    ("overlayFlipH", "overlay_flip_h"),
    ("overlayPosition", "overlay_position"),
    ("overlayHueShift", "overlay_hue_shift"),
    ("overlayColorMultiply", "overlay_color_multiply"),
    ("overlayColorAdd", "overlay_color_add"),
    ("obsStartupEnabled", "obs_startup_enabled"),
    ("disableObsCloseWarning", "disable_obs_close_warning"),
    ("closeToTray", "close_to_tray"),
    ("allowSleepWhileActive", "allow_sleep_while_active"),
    ("pinObsTrayIcon", "pin_obs_tray_icon"),
    ("clipNotificationEnabled", "clip_notification_enabled"),
    ("recordingNotificationEnabled", "recording_notification_enabled"),
    ("debugLoggingEnabled", "debug_logging_enabled"),
    ("clipSoundVolume", "clip_sound_volume"),
    ("recordingSoundVolume", "recording_sound_volume"),
    ("micDeviceId", "microphone_device_id"),
    ("shareMode", "share_mode"),
    ("discord_screenshare_enabled", "discord_screenshare_enabled"),
    ("discordScreenshareEnabled", "discord_screenshare_enabled"),
    ("discord_output_mode", "discord_output_mode"),
    ("discord_projector_enabled", "discord_projector_enabled"),
    ("discord_projector_width", "discord_projector_width"),
    ("discord_projector_height", "discord_projector_height"),
    ("discord_projector_visible_pixels", "discord_projector_visible_pixels"),
    ("discord_projector_monitor_index", "discord_projector_monitor_index"),
    ("discord_projector_edge", "discord_projector_edge"),
    ("discord_projector_title_hint", "discord_projector_title_hint"),
    ("discord_projector_hide_taskbar", "discord_projector_hide_taskbar"),
    ("screenshareCaptureMode", "screenshare_capture_mode"),
    ("screenshare_capture_mode", "screenshare_capture_mode"),
    ("screenshareGameWindow", "screenshare_game_window"),
    ("screenshare_game_window", "screenshare_game_window"),
    ("screenshareGameOverrides", "screenshare_game_overrides"),
    ("screenshare_game_overrides", "screenshare_game_overrides"),
    ("screenshareAutoGameKeepFocused", "screenshare_auto_game_keep_focused"),
    ("screenshare_auto_game_keep_focused", "screenshare_auto_game_keep_focused"),
    ("motionBlurEnabled", "motion_blur_enabled"),
    ("motionBlurStrength", "motion_blur_strength"),
];

// the settings changed since the last setup run, from the settings file of the helper.
fn runtime_settings_overlay() -> Map<String, Value> {
    let mut mapped = Map::new();
    let path = runtime_settings_file();
    if !path.is_file() {
        return mapped;
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return mapped;
    };
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let Ok(Value::Object(runtime)) = serde_json::from_str::<Value>(clean) else {
        return mapped;
    };

    for &(src, dst) in RUNTIME_KEY_MAP {
        if let Some(val) = runtime.get(src) {
            mapped.insert(dst.into(), val.clone());
        }
    }
    if let Some(clip_dir_val) = runtime.get("clipDir") {
        let mut clip_dir = value_as_string(Some(clip_dir_val)).trim().to_string();
        // a default folder that already holds the clips of this install stays where it is, now named, since the default moved to the known folder
        if clip_dir.is_empty()
            && let Some(legacy) = windows_env::legacy_clip_dir_with_clips()
        {
            clip_dir = legacy.to_string_lossy().replace('\\', "/");
        }
        mapped.insert(
            "recording_path".into(),
            json!(if !clip_dir.is_empty() { clip_dir } else { default_recording_path() }),
        );
    }
    if let Some(Value::Object(kb)) = runtime.get("clipKeybind") {
        mapped.insert("clip_keybind".into(), Value::Object(kb.clone()));
    }
    if let Some(Value::Object(kb)) = runtime.get("recordingKeybind") {
        mapped.insert("recording_keybind".into(), Value::Object(kb.clone()));
    }
    mapped
}

// return saved preferences, or defaults if the file is missing/corrupt.
pub fn load_prefs(clean_install: bool) -> Preferences {
    if clean_install {
        return Preferences::default();
    }
    let mut data = Map::new();
    let mut file = prefs_file();
    if !file.is_file() && setup_cache_prefs_file().is_file() {
        file = setup_cache_prefs_file();
    }
    if file.is_file()
        && let Ok(raw) = fs::read_to_string(&file)
        && let Ok(Value::Object(loaded)) = serde_json::from_str::<Value>(raw.strip_prefix('\u{FEFF}').unwrap_or(&raw))
    {
        data = loaded;
    }
    for (k, v) in runtime_settings_overlay() {
        data.insert(k, v);
    }

    let get_str = |key: &str, fallback: &str| -> String {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| fallback.to_string())
    };

    let mut codec_pref = get_str("codec_preference", DEFAULT_CODEC_PREFERENCE);
    if !ALLOWED_CODEC_PREFERENCES.contains(&codec_pref.as_str()) {
        codec_pref = DEFAULT_CODEC_PREFERENCE.into();
    }

    let mut compression_mode = get_str("compression_mode", DEFAULT_COMPRESSION_MODE);
    if !LIMIT_COMPRESSION_MODES.contains(&compression_mode.as_str()) {
        compression_mode = DEFAULT_COMPRESSION_MODE.into();
    }

    let mut overlay_style = get_str("overlay_style", DEFAULT_OVERLAY_STYLE);
    if !LIMIT_OVERLAY_STYLES.contains(&overlay_style.as_str()) {
        overlay_style = DEFAULT_OVERLAY_STYLE.into();
    }
    let input_overlay_enabled = overlay_style != "off";

    let mut bongo_mode = get_str("bongo_mode", DEFAULT_BONGO_MODE);
    if !LIMIT_BONGO_MODES.contains(&bongo_mode.as_str()) {
        bongo_mode = DEFAULT_BONGO_MODE.into();
    }

    let mut share_mode = get_str("share_mode", DEFAULT_SHARE_MODE);
    if share_mode == "share_bridge" || share_mode == "virtual_camera_legacy" {
        share_mode = DEFAULT_SHARE_MODE.into();
    }
    if !ALLOWED_SHARE_MODES.contains(&share_mode.as_str()) {
        share_mode = DEFAULT_SHARE_MODE.into();
    }
    if share_mode == "vcam" || share_mode == "screenshare" {
        share_mode = DEFAULT_SHARE_MODE.into();
    }

    let mut discord_output_mode = get_str("discord_output_mode", DEFAULT_DISCORD_OUTPUT_MODE);
    if discord_output_mode == "share_bridge" || discord_output_mode == "virtual_camera_legacy" {
        discord_output_mode = DEFAULT_DISCORD_OUTPUT_MODE.into();
    }
    if !ALLOWED_DISCORD_OUTPUT_MODES.contains(&discord_output_mode.as_str()) {
        discord_output_mode = DEFAULT_DISCORD_OUTPUT_MODE.into();
    }

    let mut discord_projector_edge = get_str("discord_projector_edge", DEFAULT_DISCORD_PROJECTOR_EDGE);
    if !LIMIT_DISCORD_PROJECTOR_EDGES.contains(&discord_projector_edge.as_str()) {
        discord_projector_edge = DEFAULT_DISCORD_PROJECTOR_EDGE.into();
    }

    let mut discord_projector_title_hint = data
        .get("discord_projector_title_hint")
        .map(|v| value_as_string(Some(v)))
        .unwrap_or_else(|| DEFAULT_DISCORD_PROJECTOR_TITLE_HINT.into())
        .trim()
        .to_string();
    if discord_projector_title_hint.is_empty()
        || discord_projector_title_hint.chars().count() > LIMIT_DISCORD_PROJECTOR_TITLE_HINT_MAX_LENGTH as usize
        || discord_projector_title_hint.chars().any(|c| (c as u32) < 32)
    {
        discord_projector_title_hint = DEFAULT_DISCORD_PROJECTOR_TITLE_HINT.into();
    }

    let mut screenshare_capture_mode = get_str("screenshare_capture_mode", DEFAULT_SCREENSHARE_CAPTURE_MODE);
    if !LIMIT_SCREENSHARE_CAPTURE_MODES.contains(&screenshare_capture_mode.as_str()) {
        screenshare_capture_mode = DEFAULT_SCREENSHARE_CAPTURE_MODE.into();
    }

    let mut screenshare_game_window = data
        .get("screenshare_game_window")
        .map(|v| value_as_string(Some(v)))
        .unwrap_or_else(|| DEFAULT_SCREENSHARE_GAME_WINDOW.into())
        .trim()
        .to_string();
    if screenshare_game_window.chars().count() > LIMIT_SCREENSHARE_GAME_WINDOW_MAX_LENGTH as usize
        || screenshare_game_window.chars().any(|c| (c as u32) < 32)
    {
        screenshare_game_window = DEFAULT_SCREENSHARE_GAME_WINDOW.into();
    }
    let screenshare_game_overrides = coerce_game_overrides(data.get("screenshare_game_overrides"));

    let mut recording_preset = get_str("recording_preset", DEFAULT_RECORDING_PRESET);
    if !LIMIT_RECORDING_PRESETS.contains(&recording_preset.as_str()) {
        recording_preset = DEFAULT_RECORDING_PRESET.into();
    }

    Preferences {
        recording_preset,
        input_overlay_enabled,
        overlay_style,
        bongo_mode,
        overlay_opacity: coerce_int_range(data.get("overlay_opacity"), DEFAULT_OVERLAY_OPACITY, LIMIT_OVERLAY_OPACITY_MIN, LIMIT_OVERLAY_OPACITY_MAX),
        overlay_scale: coerce_int_range(data.get("overlay_scale"), DEFAULT_OVERLAY_SCALE, LIMIT_OVERLAY_SCALE_MIN, LIMIT_OVERLAY_SCALE_MAX),
        overlay_rotation: coerce_int_range(data.get("overlay_rotation"), DEFAULT_OVERLAY_ROTATION, LIMIT_OVERLAY_ROTATION_MIN, LIMIT_OVERLAY_ROTATION_MAX),
        overlay_flip_h: coerce_bool(data.get("overlay_flip_h"), DEFAULT_OVERLAY_FLIP_H),
        overlay_position: coerce_overlay_position(data.get("overlay_position")),
        overlay_hue_shift: coerce_float_range(data.get("overlay_hue_shift"), DEFAULT_OVERLAY_HUE_SHIFT as f64, LIMIT_OVERLAY_HUE_SHIFT_MIN, LIMIT_OVERLAY_HUE_SHIFT_MAX),
        overlay_color_multiply: coerce_hex_color(data.get("overlay_color_multiply"), DEFAULT_OVERLAY_COLOR_MULTIPLY),
        overlay_color_add: coerce_hex_color(data.get("overlay_color_add"), DEFAULT_OVERLAY_COLOR_ADD),
        microphone_device_id: get_str("microphone_device_id", audio::DEFAULT_DEVICE_ID),
        microphone_name: get_str("microphone_name", audio::DEFAULT_DEVICE_NAME),
        replay_buffer_seconds: coerce_int_range(data.get("replay_buffer_seconds"), DEFAULT_REPLAY_SECONDS, LIMIT_REPLAY_SECONDS_MIN, LIMIT_REPLAY_SECONDS_MAX),
        recording_path: get_str("recording_path", &default_recording_path()),
        clip_keybind: coerce_keybind(data.get("clip_keybind")),
        recording_keybind: coerce_optional_keybind(data.get("recording_keybind")),
        codec_preference: codec_pref,
        compression_mode,
        obs_startup_enabled: coerce_bool(data.get("obs_startup_enabled"), DEFAULT_OBS_STARTUP_ENABLED),
        disable_obs_close_warning: coerce_bool(data.get("disable_obs_close_warning"), DEFAULT_DISABLE_OBS_CLOSE_WARNING),
        close_to_tray: coerce_bool(data.get("close_to_tray"), DEFAULT_CLOSE_TO_TRAY),
        allow_sleep_while_active: coerce_bool(data.get("allow_sleep_while_active"), DEFAULT_ALLOW_SLEEP_WHILE_ACTIVE),
        pin_obs_tray_icon: coerce_bool(data.get("pin_obs_tray_icon"), DEFAULT_PIN_OBS_TRAY_ICON),
        clip_notification_enabled: coerce_bool(data.get("clip_notification_enabled"), DEFAULT_CLIP_NOTIFICATION_ENABLED),
        recording_notification_enabled: coerce_bool(data.get("recording_notification_enabled"), DEFAULT_RECORDING_NOTIFICATION_ENABLED),
        debug_logging_enabled: coerce_bool(data.get("debug_logging_enabled"), DEFAULT_DEBUG_LOGGING_ENABLED),
        clip_sound_volume: coerce_int_range(data.get("clip_sound_volume"), DEFAULT_CLIP_SOUND_VOLUME, LIMIT_SOUND_VOLUME_MIN, LIMIT_SOUND_VOLUME_MAX),
        recording_sound_volume: coerce_int_range(data.get("recording_sound_volume"), DEFAULT_RECORDING_SOUND_VOLUME, LIMIT_SOUND_VOLUME_MIN, LIMIT_SOUND_VOLUME_MAX),
        share_mode,
        discord_screenshare_enabled: coerce_bool(data.get("discord_screenshare_enabled"), DEFAULT_DISCORD_SCREENSHARE_ENABLED),
        discord_output_mode,
        discord_projector_enabled: coerce_bool(data.get("discord_projector_enabled"), DEFAULT_DISCORD_PROJECTOR_ENABLED),
        discord_projector_width: coerce_int_range(data.get("discord_projector_width"), DEFAULT_DISCORD_PROJECTOR_WIDTH, 0, LIMIT_DISCORD_PROJECTOR_WIDTH_MAX),
        discord_projector_height: coerce_int_range(data.get("discord_projector_height"), DEFAULT_DISCORD_PROJECTOR_HEIGHT, 0, LIMIT_DISCORD_PROJECTOR_HEIGHT_MAX),
        discord_projector_visible_pixels: coerce_int_range(data.get("discord_projector_visible_pixels"), DEFAULT_DISCORD_PROJECTOR_VISIBLE_PIXELS, 0, LIMIT_DISCORD_PROJECTOR_VISIBLE_PIXELS_MAX),
        discord_projector_monitor_index: coerce_int_range(data.get("discord_projector_monitor_index"), DEFAULT_DISCORD_PROJECTOR_MONITOR_INDEX, 0, LIMIT_DISCORD_PROJECTOR_MONITOR_INDEX_MAX),
        discord_projector_edge,
        discord_projector_title_hint,
        discord_projector_hide_taskbar: coerce_bool(data.get("discord_projector_hide_taskbar"), DEFAULT_DISCORD_PROJECTOR_HIDE_TASKBAR),
        screenshare_capture_mode,
        screenshare_game_window,
        screenshare_game_overrides,
        screenshare_auto_game_keep_focused: coerce_bool(data.get("screenshare_auto_game_keep_focused"), DEFAULT_SCREENSHARE_AUTO_GAME_KEEP_FOCUSED),
        motion_blur_enabled: coerce_bool(data.get("motion_blur_enabled"), DEFAULT_MOTION_BLUR_ENABLED),
        motion_blur_strength: coerce_float_range(data.get("motion_blur_strength"), DEFAULT_MOTION_BLUR_STRENGTH, LIMIT_MOTION_BLUR_STRENGTH_MIN, LIMIT_MOTION_BLUR_STRENGTH_MAX),
    }
}
