// OBS hotkey sync, hotkey capture lease, and open-clips hotkey push
use crate::locales;
use crate::pipe_client;
use crate::settings::{obs_config, schema, store};
use crate::state::state;
use serde_json::{Value, json};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const CAPTURE_LEASE: Duration = Duration::from_secs(15);

#[derive(Default)]
struct CaptureState {
    owner: Option<String>,
    expires: Option<Instant>,
}

fn capture_state() -> &'static Mutex<CaptureState> {
    static STATE: OnceLock<Mutex<CaptureState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(CaptureState::default()))
}

pub fn sync_recording_keybind_from_obs(mut settings: Value) -> Value {
    let start = obs_config::get_obs_profile_parameter_safe("Hotkeys", "OBSBasic.StartRecording");
    let stop = obs_config::get_obs_profile_parameter_safe("Hotkeys", "OBSBasic.StopRecording");
    if !start.ok || !stop.ok {
        return settings;
    }
    let start_json = start
        .data
        .as_ref()
        .and_then(|d| d.get("parameterValue"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let stop_json = stop
        .data
        .as_ref()
        .and_then(|d| d.get("parameterValue"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let start_binding = obs_config::convert_recording_basic_ini_to_keybind(start_json, 0);
    let start_extra = obs_config::convert_recording_basic_ini_to_keybind(start_json, 1);
    let stop_binding = obs_config::convert_recording_basic_ini_to_keybind(stop_json, 0);
    let stop_extra = obs_config::convert_recording_basic_ini_to_keybind(stop_json, 1);
    let shared = start_binding == stop_binding && start_extra == stop_extra;
    if let Some(obj) = settings.as_object_mut() {
        obj.insert("recordingKeybind".into(), start_binding);
        obj.insert("recordingKeybindExtra".into(), start_extra);
        obj.insert(
            "recordingStopKeybind".into(),
            if shared { Value::Null } else { stop_binding },
        );
        obj.insert(
            "recordingStopKeybindExtra".into(),
            if shared { Value::Null } else { stop_extra },
        );
    }
    settings
}

pub fn recording_stop_hotkey(settings: &Value) -> String {
    if let Some(stop @ Value::Object(_)) = settings.get("recordingStopKeybind") {
        obs_config::convert_recording_keybind_to_basic_ini(
            Some(stop),
            settings.get("recordingStopKeybindExtra"),
        )
    } else {
        obs_config::convert_recording_keybind_to_basic_ini(
            settings.get("recordingKeybind"),
            settings.get("recordingKeybindExtra"),
        )
    }
}

pub fn hotkey_signature(settings: &Value) -> String {
    json!({
        "clip": settings.get("clipKeybind"),
        "clipExtra": settings.get("clipKeybindExtra"),
        "recording": settings.get("recordingKeybind"),
        "recordingExtra": settings.get("recordingKeybindExtra"),
        "recordingStop": settings.get("recordingStopKeybind"),
        "recordingStopExtra": settings.get("recordingStopKeybindExtra"),
        "screenshot": settings.get("screenshotKeybind"),
        "screenshotExtra": settings.get("screenshotKeybindExtra"),
    })
    .to_string()
}

pub fn sync_screenshot_keybind_from_obs(mut settings: Value) -> Value {
    let shot = obs_config::get_obs_profile_parameter_safe("Hotkeys", "OBSBasic.Screenshot");
    if !shot.ok {
        return settings;
    }
    let raw = shot
        .data
        .as_ref()
        .and_then(|d| d.get("parameterValue"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let combo = obs_config::convert_recording_basic_ini_to_keybind(raw, 0);
    let extra = obs_config::convert_recording_basic_ini_to_keybind(raw, 1);
    if let Some(obj) = settings.as_object_mut() {
        if obj.get("screenshotKeybind") != Some(&combo) {
            obj.insert("screenshotKeybind".into(), combo);
        }
        if obj.get("screenshotKeybindExtra") != Some(&extra) {
            obj.insert("screenshotKeybindExtra".into(), extra);
        }
    }
    settings
}

pub fn sync_hotkeys_from_obs(mut settings: Value) -> Value {
    let before = hotkey_signature(&settings);
    let clip = obs_config::get_replay_buffer_hotkey_json();
    if clip.ok {
        let raw = clip
            .data
            .as_ref()
            .and_then(|d| d.get("parameterValue"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let combo = obs_config::convert_clip_basic_ini_to_keybind(raw, 0);
        if combo.get("key").is_some() {
            let extra = obs_config::convert_clip_basic_ini_to_keybind(raw, 1);
            if let Some(obj) = settings.as_object_mut() {
                if obj.get("clipKeybind") != Some(&combo) {
                    obj.insert("clipKeybind".into(), combo);
                }
                if obj.get("clipKeybindExtra") != Some(&extra) {
                    obj.insert("clipKeybindExtra".into(), extra);
                }
            }
        }
    }
    settings = sync_recording_keybind_from_obs(settings);
    settings = sync_screenshot_keybind_from_obs(settings);
    if before != hotkey_signature(&settings) {
        let _ = store::with_gate(|| schema::write_settings(&settings));
    }
    settings
}

pub fn sync_replay_buffer_seconds_from_obs(mut settings: Value) -> Value {
    let rb = obs_config::get_obs_profile_parameter_value("AdvOut", "RecRBTime");
    if rb.get("ok").and_then(Value::as_bool) != Some(true) {
        return settings;
    }
    let Ok(secs) = rb
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .parse::<i32>()
    else {
        return settings;
    };
    let clamped = secs.clamp(
        crate::shared_values::LIMIT_REPLAY_SECONDS_MIN,
        crate::shared_values::LIMIT_REPLAY_SECONDS_MAX,
    );
    if secs <= 0
        || settings.get("replaySeconds").and_then(Value::as_i64) == Some(clamped as i64)
    {
        return settings;
    }
    if let Some(obj) = settings.as_object_mut() {
        obj.insert("replaySeconds".into(), json!(clamped));
    }
    let _ = store::with_gate(|| schema::write_settings(&settings));
    settings
}

fn is_valid_guid_n(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn capture_failure() -> Value {
    json!({
        "ok": false,
        "message": locales::message("common.hotkeyCaptureFailed", &[]),
    })
}

fn end_capture_locked(st: &mut CaptureState) -> bool {
    st.owner = None;
    st.expires = None;
    pipe_client::apply_obs_config("HOTKEYCAPTURE", "0", 1500)
}

pub fn set_hotkey_capture(active: bool, owner: &str) -> Value {
    if !is_valid_guid_n(owner) {
        return capture_failure();
    }
    let _g = state().hotkey_capture_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut st = capture_state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(exp) = st.expires
        && Instant::now() >= exp
    {
        st.owner = None;
        st.expires = None;
    }
    if !active {
        if st.owner.as_deref() != Some(owner) {
            return json!({ "ok": true, "active": false });
        }
        return if end_capture_locked(&mut st) {
            json!({ "ok": true, "active": false })
        } else {
            capture_failure()
        };
    }
    if let Some(ref cur) = st.owner
        && cur != owner
    {
        return capture_failure();
    }
    if !pipe_client::apply_obs_config("HOTKEYCAPTURE", "1", 1500) {
        let _ = end_capture_locked(&mut st);
        return capture_failure();
    }
    st.owner = Some(owner.to_string());
    st.expires = Some(Instant::now() + CAPTURE_LEASE);
    json!({ "ok": true, "active": true })
}

pub fn ensure_hotkey_capture_released(hotkeys_changed: bool) -> Value {
    let _g = state().hotkey_capture_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut st = capture_state().lock().unwrap_or_else(|e| e.into_inner());
    let expired = st.expires.is_none_or(|e| Instant::now() >= e);
    if !hotkeys_changed || st.owner.is_none() || expired || end_capture_locked(&mut st) {
        return json!({ "ok": true, "warnings": [], "applied": [] });
    }
    json!({
        "ok": false,
        "warnings": [locales::message(
            "settings.hotkeysNotRestoredError",
            &[("error", locales::message("common.hotkeyCaptureFailed", &[]))],
        )],
        "applied": [],
    })
}

pub fn apply_open_clips_hotkeys(settings: &Value) -> bool {
    let bindings = json!({
        "openClipsKeybind": settings.get("openClipsKeybind"),
        "openClipsKeybindExtra": settings.get("openClipsKeybindExtra"),
    })
    .to_string();
    pipe_client::apply_obs_config("OPENCLIPSKEYS", &bindings, 1500)
}
