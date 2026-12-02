// splice user prefs into bundled obs config files (basic.ini, recordencoder.json, scenes json, user.ini, global.ini)
use crate::config;
use crate::display;
use crate::error::SetupError;
use crate::gpu_adapters;
use crate::keybind;
use crate::prefs::{self, Preferences};
use crate::recording::{self, RecordingPreset};
use crate::shader_filter;
use crate::setup_locale;
use regex::Regex;
use replaykit_shared::audio_volume;
use replaykit_shared::gpu_encoder::{self, EncoderChoice};
use replaykit_shared::obs_ini;
use replaykit_shared::overlay_scene::{self, ContentRect, Fit, LayoutDef, PickedLayout};
use replaykit_shared::values::*;
use replaykit_shared::windows_env;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use zip::ZipArchive;

// a clean re-install is meant to behave like a first install: the two view toggles then take the bundled off state again, while DockState and geometry still stay with the live window so the plugin layout marker keeps matching
static CLEAN_REINSTALL: AtomicBool = AtomicBool::new(false);

pub fn set_clean_reinstall(val: bool) {
    CLEAN_REINSTALL.store(val, Ordering::SeqCst);
}

pub fn clean_reinstall() -> bool {
    CLEAN_REINSTALL.load(Ordering::SeqCst)
}

struct CachedEncoder {
    codec_preference: String,
    recording_preset: String,
    compression_mode: String,
    choice: EncoderChoice,
}

fn encoder_cache() -> &'static Mutex<Option<CachedEncoder>> {
    static CACHE: OnceLock<Mutex<Option<CachedEncoder>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

// pick the recording encoder once per install, memoised across basic.ini + recordencoder.json writes.
fn resolve_encoder(prefs: &Preferences) -> Result<EncoderChoice, SetupError> {
    let mut guard = encoder_cache().lock().unwrap();
    if let Some(ref c) = *guard
        && c.codec_preference == prefs.codec_preference
        && c.recording_preset == prefs.recording_preset
        && c.compression_mode == prefs.compression_mode
    {
        return Ok(c.choice.clone());
    }
    let preset = recording::get_preset(&prefs.recording_preset)?;
    let primary = gpu_adapters::primary_gpu();
    let choice = gpu_encoder::pick_encoder(
        primary.as_ref(),
        &prefs.codec_preference,
        preset.cqp_target,
        &prefs.compression_mode,
    );
    *guard = Some(CachedEncoder {
        codec_preference: prefs.codec_preference.clone(),
        recording_preset: prefs.recording_preset.clone(),
        compression_mode: prefs.compression_mode.clone(),
        choice: choice.clone(),
    });
    Ok(choice)
}

// force a re-pick on the next encoder resolve (e.g. user swapped gpu between runs).
#[allow(dead_code)]
pub fn reset_encoder_cache() {
    *encoder_cache().lock().unwrap() = None;
}

fn even_dimension(value: f64) -> i32 {
    let mut number = (value.round() as i32).clamp(2, 4096);
    if number % 2 != 0 {
        number -= 1;
    }
    number.max(2)
}

fn scaled_even_size(source_w: i32, source_h: i32, max_w: i32, max_h: i32) -> (i32, i32) {
    if source_w < 2 || source_h < 2 || max_w < 2 || max_h < 2 {
        return (1920, 1080);
    }
    let scale = 1.0f64.min((max_w as f64 / source_w as f64).min(max_h as f64 / source_h as f64));
    (
        even_dimension(source_w as f64 * scale),
        even_dimension(source_h as f64 * scale),
    )
}

fn preset_video_ini(prefs: &Preferences) -> Result<HashMap<String, String>, SetupError> {
    let preset = recording::get_preset(&prefs.recording_preset)?;
    let mut video: HashMap<String, String> = preset
        .basic_ini
        .iter()
        .find(|&&(sec, _)| sec == "Video")
        .map(|&(_, pairs)| {
            pairs
                .iter()
                .map(|&(k, v)| (k.to_string(), v.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(primary) = display::primary_display()
        && primary.width >= 320
        && primary.height >= 240
    {
        let target_w = video
            .get("OutputCX")
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(1920);
        let target_h = video
            .get("OutputCY")
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(1080);
        let (base_w, base_h) = scaled_even_size(primary.width, primary.height, 4096, 4096);
        let (output_w, output_h) = scaled_even_size(base_w, base_h, target_w, target_h);
        video.insert("BaseCX".into(), base_w.to_string());
        video.insert("BaseCY".into(), base_h.to_string());
        video.insert("OutputCX".into(), output_w.to_string());
        video.insert("OutputCY".into(), output_h.to_string());
    }
    video.insert("ScaleType".into(), "lanczos".into());
    Ok(video)
}

const MIN_RB_SIZE_MB: i32 = 32;
// realistic peak cqp bitrate per preset tier (mbps) -- a high-motion scene at that resolution/cqp_target, not a padded worst-of-worst-case number. cqp output size is content-driven so this is an estimate, not exact.
fn rb_peak_mbps(preset_name: &str) -> i32 {
    match preset_name {
        "performance" => 8,
        "balanced" => 20,
        "quality" => 32,
        _ => 20,
    }
}
const RB_SAFETY_FACTOR: f64 = 1.5; // headroom over the peak estimate, not a second multiplier on top of an already-padded one

// size the replay-buffer memory cap from an actual bitrate estimate for this preset x the users chosen buffer length, so it tracks ram usage realistically instead of ballooning at long buffer lengths.
fn scaled_rb_size_mb(preset: &RecordingPreset, prefs: &Preferences) -> i32 {
    let peak_mbps = rb_peak_mbps(&preset.name);
    let mb_per_second = (peak_mbps as f64) * RB_SAFETY_FACTOR / 8.0;
    MIN_RB_SIZE_MB.max((mb_per_second * prefs.replay_buffer_seconds as f64).ceil() as i32)
}

pub fn apply_basic_ini(text: &str, prefs: &Preferences) -> Result<String, SetupError> {
    let mut text = text.to_string();
    let preset = recording::get_preset(&prefs.recording_preset)?;
    for &(section, values) in preset.basic_ini {
        if section == "Video" {
            let items = preset_video_ini(prefs)?;
            for (k, v) in &items {
                text = obs_ini::set(&text, section, k, v);
            }
        } else {
            for &(k, v) in values {
                text = obs_ini::set(&text, section, k, v);
            }
        }
    }

    let rec_tracks = if runtime_flag("recordingSeparateAudioTracks", DEFAULT_RECORDING_SEPARATE_AUDIO_TRACKS) {
        "15"
    } else {
        "1"
    };
    text = obs_ini::set(&text, "AdvOut", "RecTracks", rec_tracks);

    // advout.recencoder must match the encoder whose settings we write into recordencoder.json.
    let encoder = resolve_encoder(prefs)?;
    text = obs_ini::set(&text, "AdvOut", "RecEncoder", &encoder.obs_encoder_id);

    text = obs_ini::set(&text, "AdvOut", "RecRB", "true");
    text = obs_ini::set(&text, "AdvOut", "RecRBTime", &prefs.replay_buffer_seconds.to_string());
    text = obs_ini::set(&text, "AdvOut", "RecRBSize", &scaled_rb_size_mb(preset, prefs).to_string());

    // forward slashes -- obs accepts them in ini values and skips escaping.
    let rec_path = prefs.recording_path.replace('\\', "/");
    text = obs_ini::set(&text, "SimpleOutput", "FilePath", &rec_path);
    text = obs_ini::set(&text, "AdvOut", "RecFilePath", &rec_path);
    text = obs_ini::set(&text, "AdvOut", "FFFilePath", &rec_path);

    // the wizard sets the clip and recording keys; the extra bindings, a stop key of its own and the screenshot key come from the settings file, since the helper reads every hotkey back out of obs and would save an empty one over the setting
    let clip_extra = runtime_keybind("clipKeybindExtra");
    text = obs_ini::set(
        &text,
        "Hotkeys",
        "ReplayBuffer",
        &keybind::to_basic_ini_value(Some(&prefs.clip_keybind), clip_extra.as_ref())?,
    );
    text = obs_ini::set(
        &text,
        "Hotkeys",
        "OBSBasic.SaveReplayBuffer",
        &keybind::to_obs_hotkey_value(Some(&prefs.clip_keybind), clip_extra.as_ref())?,
    );
    if !prefs.recording_keybind.is_empty() {
        let rec_extra = runtime_keybind("recordingKeybindExtra");
        let recording_hotkey =
            keybind::to_obs_hotkey_value(Some(&prefs.recording_keybind), rec_extra.as_ref())?;
        let stop = runtime_keybind("recordingStopKeybind");
        let stop_val = if let Some(ref s) = stop {
            let stop_extra = runtime_keybind("recordingStopKeybindExtra");
            keybind::to_obs_hotkey_value(Some(s), stop_extra.as_ref())?
        } else {
            recording_hotkey.clone()
        };
        text = obs_ini::set(&text, "Hotkeys", "OBSBasic.StartRecording", &recording_hotkey);
        text = obs_ini::set(&text, "Hotkeys", "OBSBasic.StopRecording", &stop_val);
    }
    let screenshot = runtime_keybind("screenshotKeybind");
    let screenshot_extra = runtime_keybind("screenshotKeybindExtra");
    if screenshot.is_some() || screenshot_extra.is_some() {
        text = obs_ini::set(
            &text,
            "Hotkeys",
            "OBSBasic.Screenshot",
            &keybind::to_obs_hotkey_value(screenshot.as_ref(), screenshot_extra.as_ref())?,
        );
    }

    Ok(apply_share_cable_monitoring(&text))
}

// obs monitors to the share cable, which is how Share Preview carries desktop audio; a basic.ini is left as it is when the cable is not on the machine
pub fn apply_share_cable_monitoring(text: &str) -> String {
    let Some((device_id, name)) = windows_env::find_share_cable() else {
        return text.to_string();
    };
    let text = obs_ini::set(text, "Audio", "MonitoringDeviceId", &device_id);
    obs_ini::set(&text, "Audio", "MonitoringDeviceName", &name)
}

// replace recordencoder.json with the gpu-aware encoder config picked in gpu_encoder.rs.
pub fn apply_record_encoder_json(_text: &str, prefs: &Preferences) -> Result<String, SetupError> {
    let encoder = resolve_encoder(prefs)?;
    Ok(serde_json::to_string(&encoder.settings)?)
}

// the controls page must have the helpers loopback origin. a file:// dock cannot call the protected local API after CEFs local-resource policy is applied, which leaves every control in its offline state.
fn dock_url() -> String {
    format!("{HELPER_ORIGIN}/controls_app.html")
}

fn managed_dock_entry() -> Value {
    json!({
        "title": CONTROLS_DOCK_TITLE,
        "url": dock_url(),
        "uuid": CONTROLS_DOCK_UUID,
    })
}

// render basicwindow.extrabrowserdocks as json with backslashes double-escaped (obss ini parser unescapes once on read).
fn extra_browser_docks_value() -> String {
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
fn merge_extra_browser_docks_value(existing: &str) -> String {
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

// raw value from the live user.ini, or None.
fn read_live_user_ini_value(key: &str, section: &str) -> Option<String> {
    let live_path = config::obs_config().join("user.ini");
    if !live_path.is_file() {
        return None;
    }
    let live_text = fs::read_to_string(&live_path).ok()?;
    obs_ini::get(&live_text, section, key)
}

// basicwindow toggles that only ever take the bundled seed on a genuine fresh install (no live user.ini yet) -- a later run of this (an update, a repair, re-running setup) leaves whatever the user has now alone, same idea as ExtraBrowserDocks below; covers the View menu Toolbars + Status Bar checkboxes, off by default for a cleaner first look, and a user who turns either back on keeps that. DockState and geometry belong here too: the bundle carries the dock layout and window position of the machine it was made on, and the plugin folds the scenes, sources and mixer panels away only once per layout (layoutDocksApplied in window_state.ini), so a bundled DockState put back over a live one left those panels showing under the clean shell. SysTrayWhenStarted is here too since replaykit mirrors it as the start minimized setting, so an update must not put the bundled value back over the one the user chose
const FRESH_INSTALL_ONLY_BASIC_WINDOW_KEYS: &[&str] = &[
    "ShowListboxToolbars",
    "ShowStatusBar",
    "DockState",
    "geometry",
    "SysTrayWhenStarted",
];

// write one canonical custom controls dock entry and reset stale dock layout state.
pub fn apply_user_ini(text: &str, prefs: &Preferences) -> Result<String, SetupError> {
    let mut text = text.to_string();
    let clean = clean_reinstall();
    if !clean
        && let Some(theme) = read_live_user_ini_value("Theme", "Appearance")
    {
        text = obs_ini::set(&text, "Appearance", "Theme", &theme);
    }
    if let Some(mut seed) = obs_ini::get(&text, "BasicWindow", "ExtraBrowserDocks") {
        // fold the live ini into the bundle seed so user-added docks are preserved.
        let live_value = read_live_user_ini_value("ExtraBrowserDocks", "BasicWindow").unwrap_or_default();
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
        if let Some(live) = read_live_user_ini_value(key, "BasicWindow") {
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
fn combine_extra_browser_docks(bundle_value: &str, live_value: &str) -> String {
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
fn sort_keys_deep(token: &Value) -> Value {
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
const ENFORCED_GLOBAL_INI: &[(&str, &str, &str)] = &[
    ("General", "BrowserHWAccel", "true"),
    ("Audio", "DisableAudioDucking", "true"),
];

fn confirm_on_exit_value(prefs: &Preferences) -> &'static str {
    if prefs.disable_obs_close_warning {
        "false"
    } else {
        "true"
    }
}

// merge the bundled global.ini into the users existing file -- preserves installguid, [crashhandler], [locations], input-overlay plugin settings; force-sets browserhwaccel + disableaudioducking.
pub fn apply_global_ini(text: &str, prefs: &Preferences) -> Result<String, SetupError> {
    let existing_path = config::obs_config().join("global.ini");
    let mut base = if existing_path.is_file() {
        config::read_text_file_flexible(&existing_path)?
    } else {
        text.to_string() // fresh install -- start from the bundled defaults.
    };
    for &(section, key, value) in ENFORCED_GLOBAL_INI {
        base = obs_ini::set(&base, section, key, value);
    }
    base = obs_ini::set(&base, "General", "ConfirmOnExit", confirm_on_exit_value(prefs));
    Ok(base)
}

// scenes json editing
const BONGO_CAT_ITEM_ID: i64 = 13;
const MIC_SOURCE_ID: &str = "wasapi_input_capture";
const GAME_CAPTURE_HOOK_RATE_FAST: i64 = 2;
const OBS_BOUNDS_SCALE_INNER: i64 = 2; // libobs obs_bounds_type from scene-item-properties.cpp -- fit inside bounds, preserve aspect.
// the script entry obs loaded replaykit.lua through, before the plugin took over everything it did
const REPLAYKIT_SCRIPT_NAME: &str = "replaykit.lua";

// match an input-overlay preset path and capture the tail so it can be re-rooted.
fn input_overlay_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^.*?-presets[\\/](?P<tail>[^\r\n]+)$").unwrap())
}

// the clip folder as the settings and the script entry keep it: empty for the default folder (the videos known folder, which prefs::default_recording_path and the helper fall back to), else forward-slashed
fn clip_dir_setting(prefs: &Preferences) -> String {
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

fn entry_basename(entry: &Map<String, Value>) -> String {
    let path = entry
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace('\\', "/");
    path.rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn is_replaykit_entry(entry: &Map<String, Value>) -> bool {
    entry_basename(entry) == REPLAYKIT_SCRIPT_NAME
}

// the plugin does everything replaykit.lua did, so the script entry obs would load it through goes; the upload hotkey binding the script kept in its settings moves to the module key of the plugin first, unless that already has one
pub fn retire_replaykit_script_entry(data: &mut Map<String, Value>) -> bool {
    let Some(modules) = data.get_mut("modules").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut extracted_hotkey: Option<Value> = None;
    let mut removed_any = false;
    let has_own_hotkey = modules
        .get(OVERLAY_SCENE_SCENE_MODULE_KEY)
        .and_then(Value::as_object)
        .and_then(|m| m.get(OVERLAY_SCENE_UPLOAD_HOTKEY_KEY))
        .and_then(Value::as_array)
        .is_some();

    if let Some(scripts) = modules.get_mut("scripts-tool").and_then(Value::as_array_mut) {
        let mut kept = Vec::with_capacity(scripts.len());
        for item in scripts.drain(..) {
            if let Some(entry) = item.as_object()
                && is_replaykit_entry(entry)
            {
                removed_any = true;
                if !has_own_hotkey
                    && extracted_hotkey.is_none()
                    && let Some(hk) = entry
                        .get("settings")
                        .and_then(Value::as_object)
                        .and_then(|s| s.get("hotkey"))
                        .and_then(Value::as_array)
                    && !hk.is_empty()
                {
                    extracted_hotkey = Some(Value::Array(hk.clone()));
                }
                continue;
            }
            kept.push(item);
        }
        *scripts = kept;
    }

    if !removed_any {
        return false;
    }
    if let Some(hk) = extracted_hotkey {
        let own = modules
            .entry(OVERLAY_SCENE_SCENE_MODULE_KEY.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !own.is_object() {
            *own = Value::Object(Map::new());
        }
        if let Some(m) = own.as_object_mut() {
            m.insert(OVERLAY_SCENE_UPLOAD_HOTKEY_KEY.into(), hk);
        }
    }
    true
}

// fit a scene item to canvas (obs ctrl+f equivalent). sourceW/H zero -> bounds-based fallback for sources without known dimensions (game capture, no display detected).
fn fit_scene_item_to_canvas(
    item: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    source_w: i32,
    source_h: i32,
) {
    if source_w > 0 && source_h > 0 {
        // explicit-scale path: compute scale + centered pos. modern obs prefers pos_rel/bounds_rel (canvas-relative) over absolute pos/bounds, so we set both.
        let scale = (canvas_w / source_w as f64).min(canvas_h / source_h as f64);
        let scaled_w = source_w as f64 * scale;
        let scaled_h = source_h as f64 * scale;
        let pos_x = (canvas_w - scaled_w) / 2.0;
        let pos_y = (canvas_h - scaled_h) / 2.0;

        item.insert("align".into(), json!(5)); // obs_align_left | obs_align_top -- pos is top-left
        item.insert("pos".into(), json!({ "x": pos_x, "y": pos_y }));
        item.insert(
            "pos_rel".into(),
            json!({
                "x": (pos_x - canvas_w / 2.0) / (canvas_h / 2.0),
                "y": (pos_y - canvas_h / 2.0) / (canvas_h / 2.0),
            }),
        );
        item.insert("scale".into(), json!({ "x": scale, "y": scale }));
        item.insert("scale_rel".into(), json!({ "x": 1.0, "y": 1.0 }));
        item.insert("scale_ref".into(), json!({ "x": source_w as f64, "y": source_h as f64 }));
        item.insert("bounds".into(), json!({ "x": 0.0, "y": 0.0 }));
        item.insert("bounds_rel".into(), json!({ "x": 0.0, "y": 0.0 }));
        item.insert("bounds_type".into(), json!(0));
        item.insert("bounds_align".into(), json!(0));
    } else {
        // bounds-based fit. also clears bounds_rel so the bounds actualy take effect.
        item.insert("align".into(), json!(5));
        item.insert("pos".into(), json!({ "x": 0.0, "y": 0.0 }));
        item.insert("pos_rel".into(), json!({ "x": -canvas_w / canvas_h, "y": -1.0 }));
        item.insert("bounds".into(), json!({ "x": canvas_w, "y": canvas_h }));
        item.insert("bounds_rel".into(), json!({ "x": 2.0 * canvas_w / canvas_h, "y": 2.0 }));
        item.insert("bounds_type".into(), json!(OBS_BOUNDS_SCALE_INNER));
        item.insert("bounds_align".into(), json!(0));
    }
}

// (basecx, basecy) that the selected preset writes into basic.ini.
fn canvas_size(prefs: &Preferences) -> Result<(i32, i32), SetupError> {
    let video = preset_video_ini(prefs)?;
    let w = video.get("BaseCX").and_then(|s| s.parse::<i32>().ok()).unwrap_or(1920);
    let h = video.get("BaseCY").and_then(|s| s.parse::<i32>().ok()).unwrap_or(1080);
    Ok((w, h))
}

// re-root one io.overlay_image / io.layout_file under the installs preset folder. non-preset paths are left alone.
fn rewrite_overlay_path(value: &str) -> String {
    if value.is_empty() {
        return value.to_string();
    }
    let norm = value.replace('\\', "/");
    let Some(caps) = input_overlay_path_re().captures(&norm) else {
        return value.to_string();
    };
    let mut tail = caps["tail"].trim_start_matches(['/', '\\']).to_string();
    let norm_tail = tail.replace('\\', "/");
    let parts: Vec<&str> = norm_tail.split('/').filter(|p| !p.is_empty()).collect();
    if let Some(&first) = parts.first() {
        let lower = first.to_ascii_lowercase();
        if lower.starts_with("input-overlay") && lower.ends_with("-presets") {
            tail = parts[1..].join("/");
        }
    }
    let mut out = config::input_overlay_target().to_path_buf();
    for seg in tail.split('/') {
        if !seg.is_empty() {
            out.push(seg);
        }
    }
    out.to_string_lossy().replace('\\', "/")
}

// re-root the input-overlay sources image/layout settings in place.
fn resolve_overlay_paths(src: &mut Map<String, Value>) {
    let settings = src
        .entry("settings".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !settings.is_object() {
        *settings = Value::Object(Map::new());
    }
    if let Some(map) = settings.as_object_mut() {
        for key in ["io.overlay_image", "io.layout_file"] {
            if let Some(val) = map.get(key).and_then(Value::as_str).map(str::to_string) {
                map.insert(key.into(), Value::String(rewrite_overlay_path(&val)));
            }
        }
    }
}

// uuids of every input-overlay source in the scene file.
fn collect_overlay_uuids(sources: &[Value]) -> HashSet<String> {
    let mut result = HashSet::new();
    for s in sources.iter().filter_map(Value::as_object) {
        if s.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND)
            && let Some(uuid) = s.get("uuid").and_then(Value::as_str)
            && !uuid.is_empty()
        {
            result.insert(uuid.to_string());
        }
    }
    result
}

// names of groups containing input-overlay sources -- the new scene structure wraps the overlay sources in a group and toggles visibility on the group.
fn collect_overlay_group_names(sources: &[Value], groups: &[Value]) -> HashSet<String> {
    let overlay_uuids = collect_overlay_uuids(sources);
    let mut overlay_groups = HashSet::new();
    if overlay_uuids.is_empty() {
        return overlay_groups;
    }
    for grp in groups.iter().filter_map(Value::as_object) {
        if let Some(items) = grp
            .get("settings")
            .and_then(Value::as_object)
            .and_then(|s| s.get("items"))
            .and_then(Value::as_array)
        {
            for item in items.iter().filter_map(Value::as_object) {
                if let Some(su) = item.get("source_uuid").and_then(Value::as_str)
                    && overlay_uuids.contains(su)
                {
                    if let Some(name) = grp.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                    {
                        overlay_groups.insert(name.to_string());
                    }
                    break;
                }
            }
        }
    }
    overlay_groups
}

fn selected_overlay_style(prefs: &Preferences) -> &str {
    match prefs.overlay_style.as_str() {
        "input_overlay" | "bongo_cat" | "off" => &prefs.overlay_style,
        _ => "input_overlay",
    }
}

fn is_input_overlay_group(group: &Map<String, Value>, overlay_uuids: &HashSet<String>) -> bool {
    group
        .get("settings")
        .and_then(Value::as_object)
        .and_then(|s| s.get("items"))
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().filter_map(Value::as_object).any(|item| {
                item.get("source_uuid")
                    .and_then(Value::as_str)
                    .is_some_and(|u| overlay_uuids.contains(u))
            })
        })
}

fn remove_sources_by_uuid_or_id(sources: &mut Vec<Value>, uuids: &HashSet<String>, source_id: &str) {
    sources.retain(|s| {
        let Some(obj) = s.as_object() else {
            return true;
        };
        let id_match = obj.get("id").and_then(Value::as_str) == Some(source_id);
        let uuid_match = obj
            .get("uuid")
            .and_then(Value::as_str)
            .is_some_and(|u| uuids.contains(u));
        !id_match && !uuid_match
    });
}

fn remove_bongo_sources(sources: &mut Vec<Value>) {
    let mut set = HashSet::new();
    set.insert(OVERLAY_SCENE_BONGO_SOURCE_UUID.to_string());
    remove_sources_by_uuid_or_id(sources, &set, OVERLAY_SCENE_BONGO_SOURCE_KIND);
    remove_sources_by_uuid_or_id(sources, &set, OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND);
}

fn motion_blur_shader_path() -> String {
    shader_filter::motion_blur_shader()
        .to_string_lossy()
        .replace('\\', "/")
}

fn new_motion_blur_filter(source_name: &str, enabled: bool, strength: f64) -> Map<String, Value> {
    let mut filter = Map::new();
    let uuid = overlay_scene::motion_blur_filter_uuid(source_name).unwrap_or("");
    let settings = overlay_scene::motion_blur_filter_settings(&motion_blur_shader_path(), strength);
    overlay_scene::set_source_fields(
        &mut filter,
        OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME,
        uuid,
        OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
        OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
        Some(Value::Object(settings)),
        enabled,
    );
    filter
}

fn is_shaderfilter_motion_blur(filter_obj: &Map<String, Value>) -> bool {
    let shader_file = filter_obj
        .get("settings")
        .and_then(Value::as_object)
        .and_then(|s| s.get("shader_file_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace('\\', "/")
        .to_ascii_lowercase();
    filter_obj.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND)
        && shader_file.ends_with("/motion_blur.shader")
}

fn apply_motion_blur_filter(src: &mut Map<String, Value>, enabled: bool, strength: f64) {
    let source_name = src
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(managed_uuid) = overlay_scene::motion_blur_filter_uuid(&source_name) else {
        return;
    };
    let filters_val = src
        .entry("filters".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !filters_val.is_array() {
        *filters_val = Value::Array(Vec::new());
    }
    let filters = filters_val.as_array_mut().unwrap();

    let mut found = false;
    for filter_token in filters.iter_mut() {
        let Some(filter_obj) = filter_token.as_object_mut() else {
            continue;
        };
        if filter_obj.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME)
            || filter_obj.get("uuid").and_then(Value::as_str) == Some(managed_uuid)
            || filter_obj.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND)
            || is_shaderfilter_motion_blur(filter_obj)
        {
            for (k, v) in new_motion_blur_filter(&source_name, enabled, strength) {
                filter_obj.insert(k, v);
            }
            found = true;
            break;
        }
    }
    if !found {
        filters.push(Value::Object(new_motion_blur_filter(
            &source_name,
            enabled,
            strength,
        )));
    }
}

fn remove_motion_blur_filter(src: &mut Map<String, Value>) {
    let source_name = src.get("name").and_then(Value::as_str).unwrap_or("");
    let managed_uuid = overlay_scene::motion_blur_filter_uuid(source_name);
    let is_empty = {
        let Some(filters) = src.get_mut("filters").and_then(Value::as_array_mut) else {
            return;
        };
        filters.retain(|item| {
            let Some(obj) = item.as_object() else {
                return true;
            };
            obj.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME)
                && managed_uuid.is_none_or(|u| obj.get("uuid").and_then(Value::as_str) != Some(u))
                && obj.get("id").and_then(Value::as_str) != Some(OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND)
                && !is_shaderfilter_motion_blur(obj)
        });
        filters.is_empty()
    };
    if is_empty {
        src.remove("filters");
    }
}

fn new_bongo_source(prefs: &Preferences) -> Map<String, Value> {
    let mut source = Map::new();
    let settings = json!({
        "Mode": prefs.bongo_mode,
        "mode": prefs.bongo_mode,
        "width": OVERLAY_SCENE_BONGO_SOURCE_WIDTH as i64,
        "height": OVERLAY_SCENE_BONGO_SOURCE_HEIGHT as i64,
        "x": 0.0,
        "y": 0.02,
        "scale": 1.83,
        "delay": 1.0,
        "delaytime": 1.0,
        "random_motion": true,
        "breath": true,
        "eyeblink": true,
        "track": true,
        "live2d": true,
        "relative_mouse": true,
        "mouse_horizontal_flip": true,
        "mouse_vertical_flip": true,
        "mask": false,
    });
    overlay_scene::set_source_fields(
        &mut source,
        OVERLAY_SCENE_BONGO_SOURCE_NAME,
        OVERLAY_SCENE_BONGO_SOURCE_UUID,
        OVERLAY_SCENE_BONGO_SOURCE_KIND,
        OVERLAY_SCENE_BONGO_SOURCE_KIND,
        Some(settings),
        true,
    );
    source
}

fn ensure_bongo_source(sources: &mut Vec<Value>, prefs: &Preferences) -> String {
    for src_token in sources.iter_mut() {
        let Some(src) = src_token.as_object_mut() else {
            continue;
        };
        let is_match = src.get("uuid").and_then(Value::as_str) == Some(OVERLAY_SCENE_BONGO_SOURCE_UUID)
            || src.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_BONGO_SOURCE_KIND)
            || src.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND);
        if is_match {
            src.insert("name".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_NAME));
            src.insert("id".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_KIND));
            src.insert("versioned_id".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_KIND));
            src.insert("enabled".into(), json!(true));
            let new_settings = new_bongo_source(prefs)
                .remove("settings")
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(settings) = settings_val.as_object_mut() {
                for (k, v) in new_settings {
                    settings.insert(k, v);
                }
            }
            let uuid = src
                .get("uuid")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let u = uuid::Uuid::new_v4().to_string();
                    src.insert("uuid".into(), Value::String(u.clone()));
                    u
                });
            return uuid;
        }
    }
    sources.push(Value::Object(new_bongo_source(prefs)));
    OVERLAY_SCENE_BONGO_SOURCE_UUID.to_string()
}

// the mouse cursor choice for one kind of capture as the settings file of the helper holds it; on when the file or the key is not there, like the default of the helper
fn cursor_setting(key: &str) -> bool {
    runtime_flag(key, true)
}

fn runtime_string(key: &str, fallback: &str) -> String {
    let path = prefs::runtime_settings_file();
    let Ok(raw) = fs::read_to_string(&path) else {
        return fallback.to_string();
    };
    let Ok(val) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return fallback.to_string();
    };
    match val.get(key).and_then(Value::as_str).map(str::trim) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => fallback.to_string(),
    }
}

// one hotkey of the settings file of the helper, or None when it is not there, not a combo or has no key
fn runtime_keybind(key: &str) -> Option<Map<String, Value>> {
    let path = prefs::runtime_settings_file();
    let raw = fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let combo = val.get(key)?.as_object()?;
    let key_str = combo.get("key")?.as_str()?;
    if key_str.trim().is_empty() {
        return None;
    }
    let mut dict = Map::new();
    dict.insert("key".into(), Value::String(key_str.to_string()));
    for &mod_name in HOTKEY_MODIFIERS_ORDER {
        if combo.get(mod_name).and_then(Value::as_bool) == Some(true) {
            dict.insert(mod_name.into(), Value::Bool(true));
        }
    }
    Some(dict)
}

// one on or off setting of the settings file of the helper; the given value stands in when the file or the key is not there
fn runtime_flag(key: &str, fallback: bool) -> bool {
    let path = prefs::runtime_settings_file();
    let Ok(raw) = fs::read_to_string(&path) else {
        return fallback;
    };
    let Ok(val) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return fallback;
    };
    val.get(key).and_then(Value::as_bool).unwrap_or(fallback)
}

// track 1 of a recording is the mix players use; with separate audio tracks on, the pc audio, discord and the microphone also get track 2, 3 and 4 of their own
fn apply_audio_mixers(source: &mut Map<String, Value>) {
    if !runtime_flag("recordingSeparateAudioTracks", DEFAULT_RECORDING_SEPARATE_AUDIO_TRACKS) {
        return;
    }
    apply_separate_track_mixers(source);
}

// puts one of the three recording audio sources on its own track whatever the setting says, and returns whether that changed anything; the defaults migration uses it on the scene of an install that already exists
pub fn apply_separate_track_mixers(source: &mut Map<String, Value>) -> bool {
    let mixers: i64 = match source.get("name").and_then(Value::as_str) {
        Some(n) if n == OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME => 1 | 2,
        Some(n) if n == OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME => 1 | 4,
        Some(n) if n == OVERLAY_SCENE_MIC_SOURCE_NAME => 1 | 8,
        _ => return false,
    };
    let changed = source.get("mixers").and_then(Value::as_i64) != Some(mixers);
    source.insert("mixers".into(), json!(mixers));
    changed
}

fn window_capture_input_settings(prefs: &Preferences) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("window".into(), json!(prefs.screenshare_game_window));
    m.insert("method".into(), json!(2));
    m.insert("priority".into(), json!(0));
    m.insert("cursor".into(), json!(cursor_setting("showCursorWindowCapture")));
    m.insert("client_area".into(), json!(true));
    m.insert("compatibility".into(), json!(false));
    m.insert("force_sdr".into(), json!(false));
    m.insert("capture_audio".into(), json!(false));
    m
}

fn new_window_capture_source(prefs: &Preferences) -> Map<String, Value> {
    let mut source = Map::new();
    overlay_scene::set_source_fields(
        &mut source,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND,
        Some(Value::Object(window_capture_input_settings(prefs))),
        true,
    );
    source
}

fn ensure_window_capture_source(sources: &mut Vec<Value>, prefs: &Preferences) {
    for src_token in sources.iter_mut() {
        let Some(src) = src_token.as_object_mut() else {
            continue;
        };
        if src.get("uuid").and_then(Value::as_str) == Some(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID)
            || src.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME)
        {
            src.insert("name".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME));
            src.insert("uuid".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID));
            src.insert("id".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND));
            src.insert("versioned_id".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND));
            src.insert("enabled".into(), json!(true));
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(settings) = settings_val.as_object_mut() {
                for (k, v) in window_capture_input_settings(prefs) {
                    settings.insert(k, v);
                }
            }
            return;
        }
    }
    sources.push(Value::Object(new_window_capture_source(prefs)));
}

fn scene_item_ids(items: &[Value]) -> HashSet<i64> {
    let mut ids = HashSet::new();
    for item in items.iter().filter_map(Value::as_object) {
        if let Some(id) = item.get("id").and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        }) {
            ids.insert(id);
        }
    }
    ids
}

fn next_scene_item_id(items: &[Value]) -> i64 {
    let used = scene_item_ids(items);
    let mut candidate = BONGO_CAT_ITEM_ID;
    while used.contains(&candidate) {
        candidate += 1;
    }
    candidate
}

fn move_scene_item_after(items: &mut Vec<Value>, target_name: &str, after_name: &str) {
    let Some(pos) = items
        .iter()
        .position(|v| v.as_object().and_then(|o| o.get("name")).and_then(Value::as_str) == Some(target_name))
    else {
        return;
    };
    let target = items.remove(pos);
    let insert_at = items
        .iter()
        .position(|v| v.as_object().and_then(|o| o.get("name")).and_then(Value::as_str) == Some(after_name))
        .map(|i| i + 1)
        .unwrap_or(0);
    items.insert(insert_at, target);
}

fn new_capture_scene_item(
    source_name: &str,
    source_uuid: &str,
    item_id: i64,
    canvas_w: f64,
    canvas_h: f64,
    visible: bool,
) -> Value {
    let mut item = Map::new();
    item.insert("name".into(), json!(source_name));
    item.insert("source_uuid".into(), json!(source_uuid));
    item.insert("visible".into(), json!(visible));
    item.insert("locked".into(), json!(false));
    item.insert("rot".into(), json!(0.0));
    item.insert("align".into(), json!(5));
    item.insert("bounds_type".into(), json!(0));
    item.insert("bounds_align".into(), json!(0));
    item.insert("bounds_crop".into(), json!(false));
    item.insert("crop_left".into(), json!(0));
    item.insert("crop_top".into(), json!(0));
    item.insert("crop_right".into(), json!(0));
    item.insert("crop_bottom".into(), json!(0));
    item.insert("id".into(), json!(item_id));
    item.insert("group_item_backup".into(), json!(false));
    item.insert("scale_filter".into(), json!("disable"));
    item.insert("blend_method".into(), json!("default"));
    item.insert("blend_type".into(), json!("normal"));
    item.insert("show_transition".into(), json!({ "duration": 300 }));
    item.insert("hide_transition".into(), json!({ "duration": 300 }));
    item.insert("private_settings".into(), json!({}));
    fit_scene_item_to_canvas(&mut item, canvas_w, canvas_h, 0, 0);
    Value::Object(item)
}

fn scene_rel_pos(x: f64, y: f64, canvas_w: f64, canvas_h: f64) -> Value {
    json!({
        "x": (x - canvas_w / 2.0) / (canvas_h / 2.0),
        "y": (y - canvas_h / 2.0) / (canvas_h / 2.0),
    })
}

fn overlay_scale_factor(prefs: &Preferences) -> f64 {
    overlay_scene::scale_factor(prefs.overlay_scale)
}

fn overlay_opacity_value(prefs: &Preferences) -> i32 {
    overlay_scene::opacity(prefs.overlay_opacity)
}

fn overlay_hue_shift_value(prefs: &Preferences) -> f64 {
    overlay_scene::hue_shift(prefs.overlay_hue_shift)
}

fn overlay_hex_color(prefs: &Preferences, attr: &str, default: &str) -> String {
    let raw = if attr == "overlay_color_multiply" {
        &prefs.overlay_color_multiply
    } else {
        &prefs.overlay_color_add
    };
    overlay_scene::hex_color(raw, default)
}

fn has_overlay_color_adjustments(prefs: &Preferences) -> bool {
    overlay_scene::has_color_adjustments(
        overlay_hue_shift_value(prefs),
        &overlay_hex_color(prefs, "overlay_color_multiply", "#ffffff"),
        &overlay_hex_color(prefs, "overlay_color_add", "#000000"),
    )
}

fn overlay_opacity_filter_settings(prefs: &Preferences, legacy_percent: bool) -> Map<String, Value> {
    overlay_scene::opacity_filter_settings(
        overlay_opacity_value(prefs),
        overlay_hue_shift_value(prefs),
        overlay_scene::color_value(
            &overlay_hex_color(prefs, "overlay_color_multiply", "#ffffff"),
            "#ffffff",
        ),
        overlay_scene::color_value(
            &overlay_hex_color(prefs, "overlay_color_add", "#000000"),
            "#000000",
        ),
        legacy_percent,
    )
}

fn new_overlay_opacity_filter(source_name: &str, prefs: &Preferences) -> Value {
    let mut filter = Map::new();
    let uuid = overlay_scene::opacity_filter_uuid(source_name).unwrap_or("");
    overlay_scene::set_source_fields(
        &mut filter,
        OVERLAY_SCENE_OPACITY_FILTER_NAME,
        uuid,
        OVERLAY_SCENE_OPACITY_FILTER_KIND,
        OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND,
        Some(Value::Object(overlay_opacity_filter_settings(prefs, false))),
        true,
    );
    Value::Object(filter)
}

fn apply_overlay_opacity_filter(src: &mut Map<String, Value>, prefs: &Preferences) {
    let source_name = src.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let Some(managed_uuid) = overlay_scene::opacity_filter_uuid(&source_name) else {
        return;
    };
    let opacity = overlay_opacity_value(prefs);
    let has_color = has_overlay_color_adjustments(prefs);
    let existing = src
        .remove("filters")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    let mut managed_filter: Option<Map<String, Value>> = None;
    let mut kept_filters: Vec<Value> = Vec::new();
    for item_token in existing {
        if let Some(obj) = item_token.as_object()
            && (obj.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_OPACITY_FILTER_NAME)
                || obj.get("uuid").and_then(Value::as_str) == Some(managed_uuid))
        {
            if managed_filter.is_none() {
                managed_filter = Some(obj.clone());
            }
            continue;
        }
        kept_filters.push(item_token);
    }

    if let Some(mut mf) = managed_filter {
        let versioned_id = mf
            .get("versioned_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let legacy = mf.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_OPACITY_FILTER_KIND)
            && versioned_id != OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND;
        let new_settings = overlay_opacity_filter_settings(prefs, legacy);
        let fs_val = mf
            .entry("settings".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !fs_val.is_object() {
            *fs_val = Value::Object(Map::new());
        }
        if let Some(fs_map) = fs_val.as_object_mut() {
            for (k, v) in new_settings {
                fs_map.insert(k, v);
            }
        }
        mf.insert("enabled".into(), json!(true));
        kept_filters.push(Value::Object(mf));
    } else if opacity < 100 || has_color {
        kept_filters.push(new_overlay_opacity_filter(&source_name, prefs));
    }

    if !kept_filters.is_empty() {
        src.insert("filters".into(), Value::Array(kept_filters));
    }
}

fn remove_overlay_opacity_filter(src: &mut Map<String, Value>) {
    let source_name = src.get("name").and_then(Value::as_str).unwrap_or("");
    let managed_uuid = overlay_scene::opacity_filter_uuid(source_name);
    let is_empty = {
        let Some(filters) = src.get_mut("filters").and_then(Value::as_array_mut) else {
            return;
        };
        filters.retain(|item| {
            let Some(obj) = item.as_object() else {
                return true;
            };
            obj.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_OPACITY_FILTER_NAME)
                && managed_uuid.is_none_or(|u| obj.get("uuid").and_then(Value::as_str) != Some(u))
        });
        filters.is_empty()
    };
    if is_empty {
        src.remove("filters");
    }
}

// the keyboard and mouse picked in the settings of the helper, placed in their group by the rule the helper uses (shared/src/overlay_scene.rs)
struct InputOverlayState {
    group_w: f64,
    group_h: f64,
    keys_fit: Fit,
    mouse_fit: Fit,
    keyboard_files: Option<PickedLayout>,
    mouse_files: Option<PickedLayout>,
}

fn read_input_overlay_layout() -> Result<InputOverlayState, SetupError> {
    let keyboard =
        overlay_scene::find_keyboard(&runtime_string("inputOverlayKeyboard", overlay_scene::DEFAULT_KEYBOARD));
    let mouse =
        overlay_scene::find_mouse(&runtime_string("inputOverlayMouse", overlay_scene::DEFAULT_MOUSE));
    // a custom keyboard is the file the helper wrote for its keys
    let keyboard_files = if keyboard.id == overlay_scene::CUSTOM_LAYOUT {
        let json_path = config::replaykit_config().join(overlay_scene::CUSTOM_FILE);
        let sheet_path = config::replaykit_config().join(overlay_scene::CUSTOM_SHEET_FILE);
        overlay_scene::pick_layout(
            Some(&json_path.to_string_lossy()),
            Some(&sheet_path.to_string_lossy()),
            |p| fs::read_to_string(p).ok(),
            |p| std::path::Path::new(p).is_file(),
        )
    } else {
        pick_bundled_preset(keyboard)?
    };
    let pointer = pick_bundled_preset(mouse)?;
    let (keys_fit, mouse_fit_opt, group_w, group_h) =
        overlay_scene::place_input_overlay(keyboard_files.as_ref(), pointer.as_ref());
    // a mouse that is off stays in the group hidden as the default mouse, shrunk to a point in its corner, the way the helper keeps it
    let mouse_files = match pointer {
        Some(p) => Some(p),
        None => pick_bundled_preset(overlay_scene::find_mouse(overlay_scene::DEFAULT_MOUSE))?,
    };
    let mouse_fit = mouse_fit_opt.unwrap_or(Fit {
        x: 0.0,
        y: 0.0,
        scale: 0.001,
    });
    Ok(InputOverlayState {
        group_w,
        group_h,
        keys_fit,
        mouse_fit,
        keyboard_files,
        mouse_files,
    })
}

// a preset as the bundled presets zip holds it, so a fresh install reads its size before the zip is unpacked into the presets folder
fn pick_bundled_preset(layout: LayoutDef) -> Result<Option<PickedLayout>, SetupError> {
    let Ok(zip_path) = config::input_overlay_zip() else {
        return Ok(None);
    };
    let (Some(json_rel), Some(sheet_rel)) = (layout.json, layout.sheet) else {
        return Ok(None);
    };
    if !zip_path.is_file() {
        return Ok(None);
    }
    let file = File::open(&zip_path)?;
    let mut zip = ZipArchive::new(file)?;
    let mut index_by_name: HashMap<String, usize> = HashMap::new();
    for i in 0..zip.len() {
        if let Ok(entry) = zip.by_index(i) {
            let key = entry.name().replace('\\', "/");
            index_by_name.entry(key).or_insert(i);
        }
    }
    let sheet_key = format!("{BUNDLE_PRESETS_ZIP_ROOT}{sheet_rel}");
    if !index_by_name.contains_key(&sheet_key) {
        return Ok(None);
    }
    let json_key = format!("{BUNDLE_PRESETS_ZIP_ROOT}{json_rel}");
    let Some(&idx) = index_by_name.get(&json_key) else {
        return Err(setup_locale::error(
            "setup.thePresetsInTheSetupHaveNoFile",
            &[("file", json_rel)],
        ));
    };
    let mut entry = zip.by_index(idx)?;
    let mut text = String::new();
    entry.read_to_string(&mut text)?;
    Ok(overlay_scene::pick_layout(
        Some(json_rel),
        Some(sheet_rel),
        |_| Some(text),
        |_| true,
    ))
}

fn input_overlay_group_geometry(
    io: &InputOverlayState,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    content: ContentRect,
) -> (f64, f64, f64) {
    let _ = (canvas_w, canvas_h);
    let scale = overlay_scene::input_overlay_group_scale(content, overlay_scale_factor(prefs));
    let (x, y) = overlay_scene::input_overlay_corner(content, io.group_h, scale);
    (x, y, scale)
}

fn apply_input_overlay_scene_item_geometry(
    io: &InputOverlayState,
    item: &mut Map<String, Value>,
    name: &str,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    content: ContentRect,
) {
    let (group_x, group_y, group_scale) =
        input_overlay_group_geometry(io, canvas_w, canvas_h, prefs, content);
    let mouse = name == OVERLAY_SCENE_MOUSE_SOURCE_NAME;
    let fit = if mouse { io.mouse_fit } else { io.keys_fit };
    let files = if mouse {
        io.mouse_files.as_ref()
    } else {
        io.keyboard_files.as_ref()
    };
    let source_w = files
        .map(|f| f.width)
        .unwrap_or(if mouse {
            overlay_scene::DEFAULT_MOUSE_WIDTH
        } else {
            overlay_scene::DEFAULT_KEYBOARD_WIDTH
        });
    let source_h = files
        .map(|f| f.height)
        .unwrap_or(if mouse {
            overlay_scene::DEFAULT_MOUSE_HEIGHT
        } else {
            overlay_scene::DEFAULT_KEYBOARD_HEIGHT
        });
    let scale_x = fit.scale * group_scale;
    let scale_y = fit.scale * group_scale;
    let x = group_x + fit.x * group_scale;
    let y = group_y + fit.y * group_scale;
    item.insert("align".into(), json!(5));
    item.insert("pos".into(), json!({ "x": x, "y": y }));
    item.insert("pos_rel".into(), scene_rel_pos(x, y, canvas_w, canvas_h));
    item.insert("scale".into(), json!({ "x": scale_x, "y": scale_y }));
    item.insert(
        "scale_rel".into(),
        json!({
            "x": scale_x * OVERLAY_SCENE_INPUT_OVERLAY_GROUP_REF_HEIGHT / canvas_h,
            "y": scale_y * OVERLAY_SCENE_INPUT_OVERLAY_GROUP_REF_HEIGHT / canvas_h,
        }),
    );
    item.insert("scale_ref".into(), json!({ "x": source_w, "y": source_h }));
    item.insert("bounds".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_rel".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_type".into(), json!(0));
    item.insert("bounds_align".into(), json!(0));
}

fn apply_input_overlay_group_geometry(
    io: &InputOverlayState,
    item: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    content: ContentRect,
) {
    let (x, y, scale) = input_overlay_group_geometry(io, canvas_w, canvas_h, prefs, content);
    item.insert("align".into(), json!(5));
    item.insert("pos".into(), json!({ "x": x, "y": y }));
    item.insert("pos_rel".into(), scene_rel_pos(x, y, canvas_w, canvas_h));
    item.insert("scale".into(), json!({ "x": scale, "y": scale }));
    let scale_rel = overlay_scale_factor(prefs);
    item.insert("scale_rel".into(), json!({ "x": scale_rel, "y": scale_rel }));
    item.insert("scale_ref".into(), json!({ "x": canvas_w, "y": canvas_h }));
    item.insert("bounds".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_rel".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_type".into(), json!(0));
    item.insert("bounds_align".into(), json!(0));
    apply_overlay_transform(item, canvas_w, canvas_h, prefs, "input_overlay", io.group_w, io.group_h);
}

fn apply_overlay_transform(
    item: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    style: &str,
    width: f64,
    height: f64,
) {
    if let Some(position) = prefs.overlay_position.get(style).and_then(Value::as_object) {
        let px = position.get("x").and_then(Value::as_f64).unwrap_or(0.0) * canvas_w;
        let py = position.get("y").and_then(Value::as_f64).unwrap_or(0.0) * canvas_h;
        item.insert("pos".into(), json!({ "x": px, "y": py }));
    }
    if prefs.overlay_flip_h {
        let cur_x = item
            .get("pos")
            .and_then(Value::as_object)
            .and_then(|p| p.get("x"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let cur_sx = item
            .get("scale")
            .and_then(Value::as_object)
            .and_then(|s| s.get("x"))
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        let cur_srx = item
            .get("scale_rel")
            .and_then(Value::as_object)
            .and_then(|s| s.get("x"))
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        if let Some(pos) = item.get_mut("pos").and_then(Value::as_object_mut) {
            pos.insert("x".into(), json!(cur_x + width * cur_sx.abs()));
        }
        if let Some(scale) = item.get_mut("scale").and_then(Value::as_object_mut) {
            scale.insert("x".into(), json!(-cur_sx));
        }
        if let Some(scale_rel) = item.get_mut("scale_rel").and_then(Value::as_object_mut) {
            scale_rel.insert("x".into(), json!(-cur_srx));
        }
    }
    let mut transform = Map::new();
    if let Some(px) = item.get("pos").and_then(|p| p.get("x")).cloned() {
        transform.insert("positionX".into(), px);
    }
    if let Some(py) = item.get("pos").and_then(|p| p.get("y")).cloned() {
        transform.insert("positionY".into(), py);
    }
    if let Some(sx) = item.get("scale").and_then(|s| s.get("x")).cloned() {
        transform.insert("scaleX".into(), sx);
    }
    if let Some(sy) = item.get("scale").and_then(|s| s.get("y")).cloned() {
        transform.insert("scaleY".into(), sy);
    }
    if let Some(al) = item.get("align").cloned() {
        transform.insert("alignment".into(), al);
    }
    transform.insert("rotation".into(), json!(0));
    let rotated = overlay_scene::rotate_transform(
        &transform,
        prefs.overlay_rotation as f64,
        width,
        height,
    );
    let x = rotated.get("positionX").and_then(Value::as_f64).unwrap_or(0.0);
    let y = rotated.get("positionY").and_then(Value::as_f64).unwrap_or(0.0);
    item.insert("rot".into(), json!(prefs.overlay_rotation));
    item.insert("pos".into(), json!({ "x": x, "y": y }));
    item.insert("pos_rel".into(), scene_rel_pos(x, y, canvas_w, canvas_h));
}

fn apply_bongo_geometry(
    item: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    source_uuid: &str,
    content: ContentRect,
) {
    let (scale_x, scale_y) = overlay_scene::bongo_scale(content, overlay_scale_factor(prefs));
    let scale_rel_x = scale_x * OVERLAY_SCENE_BONGO_SOURCE_HEIGHT / canvas_h.max(1.0);
    let scale_rel_y = scale_y * OVERLAY_SCENE_BONGO_SOURCE_HEIGHT / canvas_h.max(1.0);
    let (x0, y0) = overlay_scene::bottom_left_corner(content, OVERLAY_SCENE_BONGO_SOURCE_HEIGHT, scale_y);
    let x = if x0.abs() < 0.001 { 0.0 } else { x0 };
    let y = if y0.abs() < 0.001 { 0.0 } else { y0 };

    item.insert("name".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_NAME));
    item.insert("source_uuid".into(), json!(source_uuid));
    item.insert("visible".into(), json!(true));
    item.insert("locked".into(), json!(false));
    item.insert("rot".into(), json!(0.0));
    item.insert(
        "scale_ref".into(),
        json!({ "x": OVERLAY_SCENE_BONGO_SOURCE_WIDTH, "y": OVERLAY_SCENE_BONGO_SOURCE_HEIGHT }),
    );
    item.insert("align".into(), json!(5));
    item.insert("bounds_type".into(), json!(0));
    item.insert("bounds_align".into(), json!(0));
    item.insert("bounds_crop".into(), json!(false));
    item.insert("crop_left".into(), json!(0));
    item.insert("crop_top".into(), json!(0));
    item.insert("crop_right".into(), json!(0));
    item.insert("crop_bottom".into(), json!(0));
    item.insert("group_item_backup".into(), json!(false));
    item.insert("pos".into(), json!({ "x": x, "y": y }));
    item.insert("pos_rel".into(), scene_rel_pos(x, y, canvas_w, canvas_h));
    item.insert("scale".into(), json!({ "x": scale_x, "y": scale_y }));
    item.insert("scale_rel".into(), json!({ "x": scale_rel_x, "y": scale_rel_y }));
    item.insert("bounds".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_rel".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("scale_filter".into(), json!("disable"));
    item.insert("blend_method".into(), json!("default"));
    item.insert("blend_type".into(), json!("normal"));
    item.insert("show_transition".into(), json!({ "duration": 300 }));
    item.insert("hide_transition".into(), json!({ "duration": 300 }));
    item.insert("private_settings".into(), json!({}));
    apply_overlay_transform(
        item,
        canvas_w,
        canvas_h,
        prefs,
        "bongo_cat",
        OVERLAY_SCENE_BONGO_SOURCE_WIDTH,
        OVERLAY_SCENE_BONGO_SOURCE_HEIGHT,
    );
}

fn new_bongo_scene_item(
    item_id: i64,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    source_uuid: &str,
    content: ContentRect,
) -> Value {
    let mut item = Map::new();
    item.insert("id".into(), json!(item_id));
    apply_bongo_geometry(&mut item, canvas_w, canvas_h, prefs, source_uuid, content);
    Value::Object(item)
}

fn ensure_bongo_scene_item(
    items: &mut Vec<Value>,
    settings: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    source_uuid: &str,
    content: ContentRect,
    keep_layout: bool,
) {
    for item_token in items.iter_mut() {
        let Some(item) = item_token.as_object_mut() else {
            continue;
        };
        if item.get("source_uuid").and_then(Value::as_str) == Some(source_uuid)
            || item.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_BONGO_SOURCE_NAME)
        {
            if !keep_layout {
                apply_bongo_geometry(item, canvas_w, canvas_h, prefs, source_uuid, content);
            }
            return;
        }
    }

    let next_id = next_scene_item_id(items);
    items.push(new_bongo_scene_item(
        next_id,
        canvas_w,
        canvas_h,
        prefs,
        source_uuid,
        content,
    ));
    let existing_counter = settings
        .get("id_counter")
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(0);
    let max_id = scene_item_ids(items).into_iter().max().unwrap_or(0);
    settings.insert("id_counter".into(), json!(existing_counter.max(max_id)));
}

fn game_capture_input_settings() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("capture_audio".into(), json!(false));
    m.insert("hook_rate".into(), json!(GAME_CAPTURE_HOOK_RATE_FAST));
    m.insert("limit_framerate".into(), json!(true));
    m.insert("capture_cursor".into(), json!(cursor_setting("showCursorGameCapture")));
    m.insert("capture_overlays".into(), json!(false));
    m.insert("anti_cheat_hook".into(), json!(true));
    m.insert("capture_mode".into(), json!("any_fullscreen"));
    m.insert("window".into(), json!(""));
    m
}

fn apply_game_capture_defaults(source: &mut Map<String, Value>) {
    if source.get("id").and_then(Value::as_str) != Some(OVERLAY_SCENE_GAME_CAPTURE_SOURCE_KIND)
        && source.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME)
    {
        return;
    }
    let settings_val = source
        .entry("settings".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !settings_val.is_object() {
        *settings_val = Value::Object(Map::new());
    }
    if let Some(settings) = settings_val.as_object_mut() {
        for (k, v) in game_capture_input_settings() {
            settings.insert(k, v);
        }
    }
}

fn apply_desktop_audio_exclusions(source: &mut Map<String, Value>) {
    if source.get("id").and_then(Value::as_str) != Some("audio_capture")
        || source.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME)
    {
        return;
    }
    let settings_val = source
        .entry("settings".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !settings_val.is_object() {
        *settings_val = Value::Object(Map::new());
    }
    if let Some(settings) = settings_val.as_object_mut() {
        settings.insert("mode".into(), json!("session"));
        let list: Vec<Value> = DESKTOP_EXCLUSIONS_PROGRAMS
            .iter()
            .map(|&name| json!({ "value": name }))
            .collect();
        settings.insert("executable_list".into(), Value::Array(list));
        settings.insert("exclude".into(), json!(true));
    }
}

// apply user prefs to the scenes file: mic device, display id, selected overlay, display + game capture fit-to-canvas, and the retired replaykit.lua script entry removed. the scene of an existing install keeps the layout of the overlay items it already has, since obs holds where they were put and sized and the installer has nothing newer about the overlay than the settings that layout came from; only items it adds are laid out here
pub fn apply_scenes_json(
    text: &str,
    prefs: &Preferences,
    user_scene: bool,
) -> Result<String, SetupError> {
    let mut root: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
    let Some(data) = root.as_object_mut() else {
        return Err(SetupError::plain("scene file is not a JSON object"));
    };

    let mut sources = data
        .remove("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let mut groups = data
        .remove("groups")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    // remove standby bongo sources
    let standby: Vec<(String, String)> = sources
        .iter()
        .filter_map(Value::as_object)
        .filter(|s| {
            let name = s.get("name").and_then(Value::as_str).unwrap_or("");
            let id = s.get("id").and_then(Value::as_str).unwrap_or("");
            (name == overlay_scene::BONGO_INACTIVE_SOURCE_NAME
                || name == overlay_scene::BONGO_SWITCHING_SOURCE_NAME)
                && (id == OVERLAY_SCENE_BONGO_SOURCE_KIND || id == OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND)
        })
        .map(|s| {
            (
                s.get("uuid").and_then(Value::as_str).unwrap_or("").to_string(),
                s.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            )
        })
        .collect();
    if !standby.is_empty() {
        for owner in sources.iter_mut().chain(groups.iter_mut()) {
            if let Some(children) = owner
                .as_object_mut()
                .and_then(|o| o.get_mut("settings"))
                .and_then(Value::as_object_mut)
                .and_then(|s| s.get_mut("items"))
                .and_then(Value::as_array_mut)
            {
                children.retain(|child| {
                    let Some(c) = child.as_object() else {
                        return true;
                    };
                    let cname = c.get("name").and_then(Value::as_str).unwrap_or("");
                    let cuuid = c.get("source_uuid").and_then(Value::as_str).unwrap_or("");
                    !standby
                        .iter()
                        .any(|(su, sn)| cname == sn || (!su.is_empty() && cuuid == su))
                });
            }
        }
        sources.retain(|src| {
            let Some(s) = src.as_object() else {
                return true;
            };
            let sname = s.get("name").and_then(Value::as_str).unwrap_or("");
            let sid = s.get("id").and_then(Value::as_str).unwrap_or("");
            !((sname == overlay_scene::BONGO_INACTIVE_SOURCE_NAME
                || sname == overlay_scene::BONGO_SWITCHING_SOURCE_NAME)
                && (sid == OVERLAY_SCENE_BONGO_SOURCE_KIND || sid == OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND))
        });
    }

    let primary = display::primary_display();
    let (canvas_w_i, canvas_h_i) = canvas_size(prefs)?;
    let canvas_w = canvas_w_i as f64;
    let canvas_h = canvas_h_i as f64;
    let overlay_style = selected_overlay_style(prefs);
    let use_input_overlay = overlay_style == "input_overlay";
    let use_bongo_cat = overlay_style == "bongo_cat";
    let use_motion_blur = prefs.motion_blur_enabled;
    let motion_blur_strength = prefs.motion_blur_strength;
    let overlay_uuids = collect_overlay_uuids(&sources);
    let overlay_group_names = collect_overlay_group_names(&sources, &groups);
    let io_state = read_input_overlay_layout()?;

    if !use_input_overlay {
        remove_sources_by_uuid_or_id(&mut sources, &overlay_uuids, OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND);
        groups.retain(|g| {
            let Some(go) = g.as_object() else {
                return false;
            };
            let name_match = go
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| overlay_group_names.contains(n));
            !name_match && !is_input_overlay_group(go, &overlay_uuids)
        });
    }

    let bongo_uuid = if use_bongo_cat {
        Some(ensure_bongo_source(&mut sources, prefs))
    } else {
        remove_bongo_sources(&mut sources);
        None
    };
    ensure_window_capture_source(&mut sources, prefs);

    let primary_w = primary.as_ref().map(|d| d.width).unwrap_or(0);
    let primary_h = primary.as_ref().map(|d| d.height).unwrap_or(0);
    let overlay_content = overlay_scene::content(canvas_w, canvas_h, primary_w as f64, primary_h as f64);

    for src_token in sources.iter_mut() {
        let Some(src) = src_token.as_object_mut() else {
            continue;
        };
        let sid = src
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if sid == MIC_SOURCE_ID {
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(m) = settings_val.as_object_mut() {
                m.insert("device_id".into(), json!(prefs.microphone_device_id));
            }
        } else if sid == OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_KIND
            && let Some(ref prim) = primary
        {
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(mon_settings) = settings_val.as_object_mut() {
                // the Display setting: "primary" or the monitor_id of one display, which the capture script keeps the source on; a chosen display that is not connected now leaves the primary showing until it is back
                let wanted = runtime_string("captureDisplay", "primary");
                let chosen = if wanted == "primary" {
                    None
                } else {
                    display::list_displays()
                        .into_iter()
                        .find(|d| d.device_id.eq_ignore_ascii_case(&wanted))
                };
                let mon_id = chosen
                    .as_ref()
                    .map(|d| d.device_id.as_str())
                    .unwrap_or(&prim.device_id);
                mon_settings.insert("monitor_id".into(), json!(mon_id));
                mon_settings.insert("replaykit_wanted_monitor_id".into(), json!(wanted));
                mon_settings.insert(
                    "capture_cursor".into(),
                    json!(cursor_setting("showCursorDisplayCapture")),
                );
                if let Some(method) = windows_env::display_capture_default(Some(mon_settings)) {
                    mon_settings.insert(windows_env::CAPTURE_METHOD_KEY.into(), json!(method));
                }
            }
        }

        apply_game_capture_defaults(src);
        if src.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME) {
            src.insert("id".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND));
            src.insert("versioned_id".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND));
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(wc) = settings_val.as_object_mut() {
                for (k, v) in window_capture_input_settings(prefs) {
                    wc.insert(k, v);
                }
            }
        }
        apply_desktop_audio_exclusions(src);
        apply_audio_mixers(src);
        audio_volume::repair_source(src);

        let src_name = src.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        if overlay_scene::motion_blur_filter_uuid(&src_name).is_some() {
            if use_motion_blur {
                apply_motion_blur_filter(src, true, motion_blur_strength);
            } else {
                remove_motion_blur_filter(src);
            }
        }

        if sid == OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND {
            src.insert("enabled".into(), json!(use_input_overlay));
            resolve_overlay_paths(src);
            if use_input_overlay {
                apply_overlay_opacity_filter(src, prefs);
            } else {
                remove_overlay_opacity_filter(src);
            }
        } else if sid == OVERLAY_SCENE_BONGO_SOURCE_KIND
            || sid == OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND
            || src_name == OVERLAY_SCENE_BONGO_SOURCE_NAME
        {
            if use_bongo_cat {
                apply_overlay_opacity_filter(src, prefs);
            }
        } else if sid == "scene" {
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            let settings = settings_val.as_object_mut().unwrap();
            let items = settings
                .remove("items")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let mut kept_items = Vec::new();
            let mode = if prefs.screenshare_capture_mode.is_empty() {
                "hybrid_auto"
            } else {
                prefs.screenshare_capture_mode.as_str()
            };
            let mut found_window_capture = false;

            for mut item_token in items {
                let Some(item) = item_token.as_object_mut() else {
                    continue;
                };
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let item_su = item
                    .get("source_uuid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                // match the overlay scene item by source_uuid so renaming the source doesnt break the toggle.
                if overlay_uuids.contains(&item_su) {
                    if use_input_overlay {
                        item.insert("visible".into(), json!(true));
                        if !user_scene {
                            apply_input_overlay_scene_item_geometry(
                                &io_state,
                                item,
                                &name,
                                canvas_w,
                                canvas_h,
                                prefs,
                                overlay_content,
                            );
                        }
                        kept_items.push(item_token);
                    }
                    continue;
                }
                // group-style structure: hide/show by group name (groups dont expose source_uuid here).
                if overlay_group_names.contains(&name) {
                    if use_input_overlay {
                        item.insert("visible".into(), json!(true));
                        if !user_scene {
                            apply_input_overlay_group_geometry(
                                &io_state,
                                item,
                                canvas_w,
                                canvas_h,
                                prefs,
                                overlay_content,
                            );
                        }
                        kept_items.push(item_token);
                    }
                    continue;
                }
                if bongo_uuid.as_deref() == Some(item_su.as_str())
                    || item_su == OVERLAY_SCENE_BONGO_SOURCE_UUID
                    || name == OVERLAY_SCENE_BONGO_SOURCE_NAME
                {
                    if use_bongo_cat
                        && let Some(ref bu) = bongo_uuid
                    {
                        if user_scene {
                            item.insert("name".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_NAME));
                            item.insert("source_uuid".into(), json!(bu));
                            item.insert("visible".into(), json!(true));
                        } else {
                            apply_bongo_geometry(item, canvas_w, canvas_h, prefs, bu, overlay_content);
                        }
                        kept_items.push(item_token);
                    }
                    continue;
                }
                if name == OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME {
                    item.insert("visible".into(), json!(mode == "hybrid_auto" || mode == "desktop"));
                    fit_scene_item_to_canvas(item, canvas_w, canvas_h, primary_w, primary_h);
                } else if name == OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME {
                    found_window_capture = true;
                    item.insert("source_uuid".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID));
                    item.insert("visible".into(), json!(mode == "game_window"));
                    fit_scene_item_to_canvas(item, canvas_w, canvas_h, 0, 0);
                } else if name == OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME {
                    item.insert("visible".into(), json!(mode == "game_auto"));
                    // game capture has no install-time source dims -- bounds-based fit lets obs scale at runtime.
                    fit_scene_item_to_canvas(item, canvas_w, canvas_h, 0, 0);
                }
                kept_items.push(item_token);
            }

            if !found_window_capture {
                let window_item = new_capture_scene_item(
                    OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
                    OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID,
                    next_scene_item_id(&kept_items),
                    canvas_w,
                    canvas_h,
                    mode == "game_window",
                );
                let insert_at = kept_items
                    .iter()
                    .position(|v| {
                        v.as_object()
                            .and_then(|o| o.get("name"))
                            .and_then(Value::as_str)
                            == Some(OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME)
                    })
                    .map(|i| i + 1)
                    .unwrap_or(0);
                kept_items.insert(insert_at, window_item);
                let existing_counter = settings
                    .get("id_counter")
                    .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                    .unwrap_or(0);
                let max_id = scene_item_ids(&kept_items).into_iter().max().unwrap_or(0);
                settings.insert("id_counter".into(), json!(existing_counter.max(max_id)));
            }
            move_scene_item_after(
                &mut kept_items,
                OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
                OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
            );

            if use_bongo_cat
                && let Some(ref bu) = bongo_uuid
            {
                ensure_bongo_scene_item(
                    &mut kept_items,
                    settings,
                    canvas_w,
                    canvas_h,
                    prefs,
                    bu,
                    overlay_content,
                    user_scene,
                );
            }
            settings.insert("items".into(), Value::Array(kept_items));
        }
    }

    data.insert("sources".into(), Value::Array(sources));
    data.insert("groups".into(), Value::Array(groups));
    retire_replaykit_script_entry(data);
    to_indented4(&root)
}

// the four-space indent the file is written with; serde_json::to_string_pretty would use two
fn to_indented4(token: &Value) -> Result<String, SetupError> {
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    token.serialize(&mut ser)?;
    Ok(String::from_utf8(buf).unwrap_or_default())
}

// rewrite content according to prefs if a transformer is registered, else return as-is.
pub fn apply_preferences(
    rel_path: &str,
    content: &str,
    prefs: &Preferences,
    user_scene: bool,
) -> Result<String, SetupError> {
    let key = rel_path.replace('\\', "/");
    let settings_rel = format!("{REPLAYKIT_FOLDER_NAME}/replaykit_settings.json");
    match key.as_str() {
        "basic/scenes/Untitled.json" => apply_scenes_json(content, prefs, user_scene),
        "basic/profiles/Untitled/basic.ini" => apply_basic_ini(content, prefs),
        "basic/profiles/Untitled/recordEncoder.json" => apply_record_encoder_json(content, prefs),
        k if k == settings_rel => apply_replaykit_settings_json(content, prefs),
        "user.ini" => apply_user_ini(content, prefs),
        "global.ini" => apply_global_ini(content, prefs),
        _ => Ok(content.to_string()),
    }
}
