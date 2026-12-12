// splice user prefs into bundled obs config files (basic.ini, recordencoder.json, scenes json, user.ini, global.ini)
use crate::config;
use crate::error::SetupError;
use crate::prefs::{self, Preferences};
use regex::Regex;
use replaykit_shared::obs_ini;
use replaykit_shared::values::*;
use replaykit_shared::windows_env;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs::{self};
use std::sync::OnceLock;

use super::*;

pub(super) fn dock_url() -> String {
    format!("{HELPER_ORIGIN}{CONTROLS_DOCK_PAGE_PATH}")
}

pub(super) fn managed_dock_entry() -> Value {
    json!({
        "title": CONTROLS_DOCK_TITLE,
        "url": dock_url(),
        "uuid": CONTROLS_DOCK_UUID,
    })
}

// render basicwindow.extrabrowserdocks as json with backslashes double-escaped (obss ini parser unescapes once on read).
pub(super) fn extra_browser_docks_value() -> String {
    let raw = serde_json::to_string(&json!([managed_dock_entry()])).unwrap_or_else(|_| "[]".into());
    raw.replace('\\', "\\\\")
}

// match the managed obs replaykit dock entry.
pub fn is_obs_replaykit_dock(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let url = obj
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace('\\', "/")
        .to_ascii_lowercase();
    let uuid = obj
        .get("uuid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace('-', "")
        .to_ascii_lowercase();
    let managed_uuid = CONTROLS_DOCK_UUID.replace('-', "").to_ascii_lowercase();
    // the stable uuid keeps repeat applies on the same row instead of stacking duplicates; the legacy title match is only for pre-uuid rows, and the url below identifies the current entry
    uuid == managed_uuid
        || title == CONTROLS_DOCK_LEGACY_TITLE.to_ascii_lowercase()
        || url.contains("obs-replaykit/obs-custom-dock/controls.html")
        || url.contains("obs-replaykit/obs-custom-dock/controls_app.html")
}

// inject our custom controls entry into the existing extrabrowserdocks array, replacing any stale obs-replaykit row. other user-added docks are preserved.
pub(super) fn merge_extra_browser_docks_value(existing: &str) -> String {
    let unescaped = existing.replace("\\\\", "\\");
    let docks: Vec<Value> = serde_json::from_str::<Value>(&unescaped)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    let target = managed_dock_entry();
    let mut rebuilt = Vec::new();
    let mut inserted = false;
    for item in docks {
        if is_obs_replaykit_dock(&item) {
            if !inserted {
                rebuilt.push(target.clone());
                inserted = true;
            }
        } else {
            rebuilt.push(item);
        }
    }
    if !inserted {
        rebuilt.push(target);
    }

    serde_json::to_string(&Value::Array(rebuilt))
        .unwrap_or_else(|_| "[]".into())
        .replace('\\', "\\\\")
}

// basicwindow toggles that only ever take the bundled seed on a genuine fresh install (no live user.ini yet) -- a later run of this (an update, a repair, re-running setup) leaves whatever the user has now alone, same idea as ExtraBrowserDocks below; covers the View menu Toolbars + Status Bar checkboxes, off by default for a cleaner first look, and a user who turns either back on keeps that. DockState and geometry belong here too: the bundle carries the dock layout and window position of the machine it was made on, and the plugin folds the scenes, sources and mixer panels away only once per layout (layoutDocksApplied in window_state.ini), so a bundled DockState put back over a live one left those panels showing under the clean shell. SysTrayWhenStarted is here too since replaykit mirrors it as the start minimized setting, so an update must not put the bundled value back over the one the user chose
pub(super) const FRESH_INSTALL_ONLY_BASIC_WINDOW_KEYS: &[&str] = &[
    "ShowListboxToolbars",
    "ShowStatusBar",
    "DockState",
    "geometry",
    "SysTrayWhenStarted",
];

// write one canonical custom controls dock entry and reset stale dock layout state.
pub fn apply_user_ini(text: &str, prefs: &Preferences) -> Result<String, SetupError> {
    let live_path = config::obs_config().join("user.ini");
    let live_text = if live_path.is_file() {
        fs::read_to_string(&live_path).ok()
    } else {
        None
    };
    apply_user_ini_with_live(text, prefs, live_text.as_deref())
}

pub(crate) fn apply_user_ini_with_live(
    text: &str,
    prefs: &Preferences,
    live_text: Option<&str>,
) -> Result<String, SetupError> {
    let live_get = |section: &str, key: &str| -> Option<String> {
        live_text.and_then(|raw| obs_ini::get(raw, section, key))
    };
    let mut text = text.to_string();
    let clean = clean_reinstall();
    if !clean
        && let Some(theme) = live_get("Appearance", "Theme")
    {
        text = obs_ini::set(&text, "Appearance", "Theme", &theme);
    }
    if let Some(mut seed) = obs_ini::get(&text, "BasicWindow", "ExtraBrowserDocks") {
        // fold the live ini into the bundle seed so user-added docks are preserved.
        let live_value = live_get("BasicWindow", "ExtraBrowserDocks").unwrap_or_default();
        if !live_value.is_empty() && live_value != seed {
            seed = combine_extra_browser_docks(&seed, &live_value);
        }
        text = obs_ini::set(
            &text,
            "BasicWindow",
            "ExtraBrowserDocks",
            &merge_extra_browser_docks_value(&seed),
        );
    } else {
        text = obs_ini::set(
            &text,
            "BasicWindow",
            "ExtraBrowserDocks",
            &extra_browser_docks_value(),
        );
    }
    for &key in FRESH_INSTALL_ONLY_BASIC_WINDOW_KEYS {
        if clean && (key == "ShowListboxToolbars" || key == "ShowStatusBar") {
            continue;
        }
        if let Some(live) = live_get("BasicWindow", key) {
            text = obs_ini::set(&text, "BasicWindow", key, &live);
        }
    }
    Ok(obs_ini::set(
        &text,
        "General",
        "ConfirmOnExit",
        confirm_on_exit_value(prefs),
    ))
}

// concat bundle + live extrabrowserdocks arrays, dedupe by json serialisation. obs-custom-dock duplicates are collapsed in the downstream merge.
pub(super) fn combine_extra_browser_docks(bundle_value: &str, live_value: &str) -> String {
    fn decode(value: &str) -> Vec<Value> {
        let unescaped = value.replace("\\\\", "\\");
        serde_json::from_str::<Value>(&unescaped)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }
    let mut combined = Vec::new();
    let mut seen = HashSet::new();
    for item in decode(bundle_value).into_iter().chain(decode(live_value)) {
        let key = serde_json::to_string(&sort_keys_deep(&item)).unwrap_or_default();
        if seen.insert(key) {
            combined.push(item);
        }
    }
    serde_json::to_string(&Value::Array(combined))
        .unwrap_or_else(|_| "[]".into())
        .replace('\\', "\\\\")
}

// recursively sorts object keys so two json values compare equal regardless of key order
pub(super) fn sort_keys_deep(token: &Value) -> Value {
    match token {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = Map::new();
            for k in keys {
                sorted.insert(k.clone(), sort_keys_deep(&map[k]));
            }
            Value::Object(sorted)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_keys_deep).collect()),
        other => other.clone(),
    }
}

// the perf and ux toggles ApplyGlobalIni forces
pub(super) const ENFORCED_GLOBAL_INI: &[(&str, &str, &str)] = &[
    ("General", "BrowserHWAccel", "true"),
    ("Audio", "DisableAudioDucking", "true"),
];

pub(super) fn confirm_on_exit_value(prefs: &Preferences) -> &'static str {
    if prefs.disable_obs_close_warning {
        "false"
    } else {
        "true"
    }
}

// merge the bundled global.ini into the users existing file -- preserves installguid, [crashhandler], [locations], input-overlay plugin settings; force-sets browserhwaccel + disableaudioducking.
pub fn apply_global_ini(text: &str, prefs: &Preferences) -> Result<String, SetupError> {
    let existing_path = config::obs_config().join("global.ini");
    let existing = if existing_path.is_file() {
        Some(config::read_text_file_flexible(&existing_path)?)
    } else {
        None
    };
    Ok(apply_global_ini_with_existing(text, prefs, existing.as_deref()))
}

pub(crate) fn apply_global_ini_with_existing(
    text: &str,
    prefs: &Preferences,
    existing: Option<&str>,
) -> String {
    let mut base = existing.unwrap_or(text).to_string();
    for &(section, key, value) in ENFORCED_GLOBAL_INI {
        base = obs_ini::set(&base, section, key, value);
    }
    obs_ini::set(&base, "General", "ConfirmOnExit", confirm_on_exit_value(prefs))
}

// scenes json editing
pub(super) const BONGO_CAT_ITEM_ID: i64 = 13;
pub(super) const MIC_SOURCE_ID: &str = "wasapi_input_capture";
pub(super) const GAME_CAPTURE_HOOK_RATE_FAST: i64 = 2;
pub(super) const OBS_BOUNDS_SCALE_INNER: i64 = 2; // libobs obs_bounds_type from scene-item-properties.cpp -- fit inside bounds, preserve aspect.
// the script entry obs loaded replaykit.lua through, before the plugin took over everything it did
pub(super) const REPLAYKIT_SCRIPT_NAME: &str = "replaykit.lua";

// match an input-overlay preset path and capture the tail so it can be re-rooted.
pub(super) fn input_overlay_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^.*?-presets[\\/](?P<tail>[^\r\n]+)$").unwrap())
}

// the clip folder as the settings and the script entry keep it: empty for the default folder (the videos known folder, which prefs::default_recording_path and the helper fall back to), else forward-slashed
pub(super) fn clip_dir_setting(prefs: &Preferences) -> String {
    let rec_dir_norm = prefs
        .recording_path
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    let default_norm = windows_env::default_clip_dir()
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if rec_dir_norm == default_norm {
        String::new()
    } else {
        prefs.recording_path.replace('\\', "/")
    }
}

// write the runtime settings consumed by the obs dock helper. _text is the bundled template being mirrored in, not the users live file -- merging onto that would still lose every setting the wizard has no field for (openClipsKeybind and anything added since this list was last touched), which is exactly what was happening on Update: the live file has real user values, gets replaced by this transforms own from-scratch object, and anything not listed below reverts as if never set. merging onto whatever is actually live on disk instead means only a genuine first install (no live file yet) starts empty.
pub fn apply_replaykit_settings_json(_text: &str, prefs: &Preferences) -> Result<String, SetupError> {
    // a file that does not parse starts over from the wizard fields, while one that cannot be read right now (a lock, a scanner) fails the step, since writing over it would drop every setting the wizard has no field for
    let runtime_path = prefs::runtime_settings_file();
    let mut obj = if runtime_path.is_file() {
        let raw = fs::read_to_string(&runtime_path)?;
        serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    } else {
        Map::new()
    };

    let clip_dir = clip_dir_setting(prefs);
    obj.insert("recordingPreset".into(), json!(prefs.recording_preset));
    obj.insert("compressionMode".into(), json!(prefs.compression_mode));
    obj.insert("codecPreference".into(), json!(prefs.codec_preference));
    obj.insert("replaySeconds".into(), json!(prefs.replay_buffer_seconds));
    obj.insert("clipDir".into(), json!(clip_dir));
    obj.insert("clipKeybind".into(), Value::Object(prefs.clip_keybind.clone()));
    obj.insert("recordingKeybind".into(), Value::Object(prefs.recording_keybind.clone()));
    obj.insert("overlayStyle".into(), json!(prefs.overlay_style));
    obj.insert("bongoMode".into(), json!(prefs.bongo_mode));
    obj.insert("overlayOpacity".into(), json!(prefs.overlay_opacity));
    obj.insert("overlayScale".into(), json!(prefs.overlay_scale));
    obj.insert("overlayRotation".into(), json!(prefs.overlay_rotation));
    obj.insert("overlayFlipH".into(), json!(prefs.overlay_flip_h));
    obj.insert("overlayPosition".into(), Value::Object(prefs.overlay_position.clone()));
    obj.insert("overlayHueShift".into(), json!(prefs.overlay_hue_shift));
    obj.insert("overlayColorMultiply".into(), json!(prefs.overlay_color_multiply));
    obj.insert("overlayColorAdd".into(), json!(prefs.overlay_color_add));
    obj.insert("obsStartupEnabled".into(), json!(prefs.obs_startup_enabled));
    obj.insert("disableObsCloseWarning".into(), json!(prefs.disable_obs_close_warning));
    obj.insert("closeToTray".into(), json!(prefs.close_to_tray));
    obj.insert("allowSleepWhileActive".into(), json!(prefs.allow_sleep_while_active));
    obj.insert("clipNotificationEnabled".into(), json!(prefs.clip_notification_enabled));
    obj.insert("recordingNotificationEnabled".into(), json!(prefs.recording_notification_enabled));
    obj.insert("debugLoggingEnabled".into(), json!(prefs.debug_logging_enabled));
    obj.insert("clipSoundVolume".into(), json!(prefs.clip_sound_volume));
    obj.insert("recordingSoundVolume".into(), json!(prefs.recording_sound_volume));
    obj.insert("shareMode".into(), json!(prefs.share_mode));
    obj.insert("discord_screenshare_enabled".into(), json!(prefs.discord_screenshare_enabled));
    obj.insert("discord_output_mode".into(), json!(prefs.discord_output_mode));
    obj.insert("discord_projector_enabled".into(), json!(prefs.discord_projector_enabled));
    obj.insert("discord_projector_width".into(), json!(prefs.discord_projector_width));
    obj.insert("discord_projector_height".into(), json!(prefs.discord_projector_height));
    obj.insert("discord_projector_visible_pixels".into(), json!(prefs.discord_projector_visible_pixels));
    obj.insert("discord_projector_monitor_index".into(), json!(prefs.discord_projector_monitor_index));
    obj.insert("discord_projector_edge".into(), json!(prefs.discord_projector_edge));
    obj.insert("discord_projector_title_hint".into(), json!(prefs.discord_projector_title_hint));
    obj.insert("discord_projector_hide_taskbar".into(), json!(prefs.discord_projector_hide_taskbar));
    obj.insert("screenshareCaptureMode".into(), json!(prefs.screenshare_capture_mode));
    obj.insert("screenshareGameWindow".into(), json!(prefs.screenshare_game_window));
    obj.insert("screenshareGameOverrides".into(), json!(prefs.screenshare_game_overrides));
    obj.insert("screenshareAutoGameKeepFocused".into(), json!(prefs.screenshare_auto_game_keep_focused));
    obj.insert("motionBlurEnabled".into(), json!(prefs.motion_blur_enabled));
    obj.insert("motionBlurStrength".into(), json!(prefs.motion_blur_strength));
    Ok(serde_json::to_string_pretty(&Value::Object(obj))?)
}

