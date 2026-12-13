pub mod ini;
pub mod overlays;
pub mod scenes;

pub use ini::*;
pub use scenes::*;
use overlays::{runtime_flag, runtime_keybind};

// splice user prefs into bundled obs config files (basic.ini, recordencoder.json, scenes json, user.ini, global.ini)
use crate::display;
use crate::error::SetupError;
use crate::gpu_adapters;
use crate::keybind;
use crate::prefs::Preferences;
use crate::recording::{self, RecordingPreset};
use replaykit_shared::gpu_encoder::{self, EncoderChoice};
use replaykit_shared::obs_ini;
use replaykit_shared::values::*;
use replaykit_shared::windows_env;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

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
    let mut guard = encoder_cache().lock().unwrap_or_else(|e| e.into_inner());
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
    *encoder_cache().lock().unwrap_or_else(|e| e.into_inner()) = None;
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
    let peak_mbps = rb_peak_mbps(preset.name);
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
    text = obs_ini::set(&text, "AdvOut", "RecEncoder", encoder.obs_encoder_id);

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    // serialize tests that toggle global CLEAN_REINSTALL
    static CLEAN_LOCK: Mutex<()> = Mutex::new(());

    fn sample_prefs() -> Preferences {
        let mut recording_keybind = serde_json::Map::new();
        recording_keybind.insert("key".into(), json!("OBS_KEY_F10"));
        Preferences {
            recording_preset: "balanced".into(),
            replay_buffer_seconds: 90,
            recording_path: r"C:\Clips\TestFolder".into(),
            disable_obs_close_warning: true,
            screenshare_capture_mode: "game_window".into(),
            overlay_style: "bongo_cat".into(),
            bongo_mode: "standard".into(),
            recording_keybind,
            ..Preferences::default()
        }
    }

    #[test]
    fn apply_basic_ini_sets_replay_buffer_paths_and_hotkeys() {
        let prefs = sample_prefs();
        let seed = "[General]\nName=Untitled\n[Video]\nBaseCX=1280\nBaseCY=720\n[AdvOut]\nRecRB=false\n";
        let out = apply_basic_ini(seed, &prefs).expect("apply_basic_ini");

        assert_eq!(obs_ini::get(&out, "AdvOut", "RecRB").as_deref(), Some("true"));
        assert_eq!(obs_ini::get(&out, "AdvOut", "RecRBTime").as_deref(), Some("90"));
        let rb_size: i32 = obs_ini::get(&out, "AdvOut", "RecRBSize")
            .expect("RecRBSize")
            .parse()
            .expect("numeric RecRBSize");
        assert!(rb_size >= 32, "expected scaled replay buffer size >= 32 MB, got {rb_size}");
        assert_eq!(obs_ini::get(&out, "SimpleOutput", "FilePath").as_deref(), Some("C:/Clips/TestFolder"));
        assert_eq!(obs_ini::get(&out, "AdvOut", "RecFilePath").as_deref(), Some("C:/Clips/TestFolder"));
        assert_eq!(obs_ini::get(&out, "AdvOut", "FFFilePath").as_deref(), Some("C:/Clips/TestFolder"));
        assert_eq!(obs_ini::get(&out, "Video", "ScaleType").as_deref(), Some("lanczos"));
        assert!(obs_ini::get(&out, "AdvOut", "RecEncoder").is_some_and(|v| !v.is_empty()));
        assert!(obs_ini::get(&out, "Hotkeys", "OBSBasic.SaveReplayBuffer").is_some());
        assert!(obs_ini::get(&out, "Hotkeys", "OBSBasic.StartRecording").is_some());
    }

    #[test]
    fn apply_user_ini_preserves_live_docks_and_window_keys_and_deduplicates_managed_dock() {
        let _guard = CLEAN_LOCK.lock().unwrap();
        set_clean_reinstall(false);
        let prefs = sample_prefs();
        let bundled = concat!(
            "[Appearance]\nTheme=com.obsproject.obs-studio.System\n",
            "[BasicWindow]\n",
            "ShowListboxToolbars=false\n",
            "ShowStatusBar=false\n",
            "DockState=BUNDLED_DOCK\n",
            "geometry=BUNDLED_GEO\n",
            "SysTrayWhenStarted=false\n",
            "ExtraBrowserDocks=[{\"title\":\"Custom Controls\",\"url\":\"http://127.0.0.1:8767/controls_app.html\"}]\n",
            "[General]\nConfirmOnExit=true\n",
        );
        let live = concat!(
            "[Appearance]\nTheme=UserCustomTheme\n",
            "[BasicWindow]\n",
            "ShowListboxToolbars=true\n",
            "ShowStatusBar=true\n",
            "DockState=LIVE_DOCK\n",
            "geometry=LIVE_GEO\n",
            "SysTrayWhenStarted=true\n",
            "ExtraBrowserDocks=[{\"title\":\"Chat\",\"url\":\"https://example.com/chat\"},{\"title\":\"OBS ReplayKit\",\"url\":\"file:///C:/old/obs-replaykit/obs-custom-dock/controls.html\"}]\n",
        );

        let out = apply_user_ini_with_live(bundled, &prefs, Some(live)).expect("apply_user_ini");
        assert_eq!(obs_ini::get(&out, "Appearance", "Theme").as_deref(), Some("UserCustomTheme"));
        assert_eq!(obs_ini::get(&out, "BasicWindow", "ShowListboxToolbars").as_deref(), Some("true"));
        assert_eq!(obs_ini::get(&out, "BasicWindow", "ShowStatusBar").as_deref(), Some("true"));
        assert_eq!(obs_ini::get(&out, "BasicWindow", "DockState").as_deref(), Some("LIVE_DOCK"));
        assert_eq!(obs_ini::get(&out, "BasicWindow", "geometry").as_deref(), Some("LIVE_GEO"));
        assert_eq!(obs_ini::get(&out, "BasicWindow", "SysTrayWhenStarted").as_deref(), Some("true"));
        assert_eq!(obs_ini::get(&out, "General", "ConfirmOnExit").as_deref(), Some("false"));

        let docks_raw = obs_ini::get(&out, "BasicWindow", "ExtraBrowserDocks")
            .expect("ExtraBrowserDocks")
            .replace("\\\\", "\\");
        let docks: Vec<Value> = serde_json::from_str(&docks_raw).expect("valid docks JSON");
        assert_eq!(docks.len(), 2, "expected user dock + single canonical ReplayKit dock: {docks:?}");
        assert!(docks.iter().any(|d| d["title"] == "Chat"));
        let managed: Vec<_> = docks.iter().filter(|d| is_obs_replaykit_dock(d)).collect();
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0]["uuid"], CONTROLS_DOCK_UUID);

        // clean reinstall resets toolbars & status bar to bundled values while keeping DockState
        set_clean_reinstall(true);
        let clean_out = apply_user_ini_with_live(bundled, &prefs, Some(live)).expect("clean apply_user_ini");
        set_clean_reinstall(false);
        assert_eq!(obs_ini::get(&clean_out, "BasicWindow", "ShowListboxToolbars").as_deref(), Some("false"));
        assert_eq!(obs_ini::get(&clean_out, "BasicWindow", "ShowStatusBar").as_deref(), Some("false"));
        assert_eq!(obs_ini::get(&clean_out, "BasicWindow", "DockState").as_deref(), Some("LIVE_DOCK"));
    }

    #[test]
    fn apply_global_ini_preserves_existing_and_enforces_required_flags() {
        let prefs = sample_prefs();
        let bundled = "[General]\nBrowserHWAccel=false\n";
        let existing = "[General]\nInstallGUID=abc-123\nBrowserHWAccel=false\n[Audio]\nDisableAudioDucking=false\n";
        let out = apply_global_ini_with_existing(bundled, &prefs, Some(existing));
        assert_eq!(obs_ini::get(&out, "General", "InstallGUID").as_deref(), Some("abc-123"));
        assert_eq!(obs_ini::get(&out, "General", "BrowserHWAccel").as_deref(), Some("true"));
        assert_eq!(obs_ini::get(&out, "Audio", "DisableAudioDucking").as_deref(), Some("true"));
        assert_eq!(obs_ini::get(&out, "General", "ConfirmOnExit").as_deref(), Some("false"));
    }

    #[test]
    fn apply_scenes_json_sets_capture_visibility_injects_window_capture_and_retires_lua_script() {
        let prefs = sample_prefs();
        let scene_json = json!({
            "current_scene": "Scene",
            "modules": {
                "scripts-tool": [
                    {
                        "path": "C:/Users/Test/AppData/Roaming/obs-studio/obs-replayKit/scripts/replaykit.lua",
                        "settings": { "hotkey": [{ "key": "OBS_KEY_F9" }] }
                    },
                    {
                        "path": "C:/other/user-script.lua",
                        "settings": {}
                    }
                ]
            },
            "sources": [
                {
                    "id": "monitor_capture",
                    "name": OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
                    "uuid": "disp-uuid",
                    "settings": {}
                },
                {
                    "id": "game_capture",
                    "name": OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME,
                    "uuid": "game-uuid",
                    "settings": {}
                },
                {
                    "id": "scene",
                    "name": "Scene",
                    "settings": {
                        "id_counter": 2,
                        "items": [
                            { "id": 1, "name": OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME, "source_uuid": "disp-uuid", "visible": true },
                            { "id": 2, "name": OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME, "source_uuid": "game-uuid", "visible": true }
                        ]
                    }
                }
            ],
            "groups": []
        });

        let out_str = apply_scenes_json(&scene_json.to_string(), &prefs, false).expect("apply_scenes_json");
        let parsed: Value = serde_json::from_str(&out_str).expect("valid output JSON");

        // legacy replaykit.lua retired and its hotkey migrated; user script kept
        let scripts = parsed["modules"]["scripts-tool"].as_array().expect("scripts-tool");
        assert_eq!(scripts.len(), 1);
        assert!(scripts[0]["path"].as_str().unwrap().contains("user-script.lua"));
        assert_eq!(
            parsed["modules"][OVERLAY_SCENE_SCENE_MODULE_KEY][OVERLAY_SCENE_UPLOAD_HOTKEY_KEY][0]["key"],
            "OBS_KEY_F9"
        );

        // capture visibility matches game_window mode and Window Capture was injected
        let scene = parsed["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "scene")
            .expect("scene source");
        let items = scene["settings"]["items"].as_array().expect("items");
        let vis = |name: &str| {
            items
                .iter()
                .find(|i| i["name"] == name)
                .and_then(|i| i["visible"].as_bool())
        };
        assert_eq!(vis(OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME), Some(false));
        assert_eq!(vis(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME), Some(true));
        assert_eq!(vis(OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME), Some(false));
        assert_eq!(vis(OVERLAY_SCENE_BONGO_SOURCE_NAME), Some(true));
    }
}
