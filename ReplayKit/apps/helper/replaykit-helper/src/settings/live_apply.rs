// runtime outputs, desktop audio mixer, Discord output, motion blur, mic/audio gain filters,
// and the master live-apply orchestrator
use crate::audio;
use crate::config;
use crate::discord;
use crate::locales;
use crate::log;
use crate::obs_request::{self, ObsResult};
use crate::settings::{bridge, hotkeys, obs_config, overlay_live, recording, scene_json, schema, store};
use crate::shared::audio_volume;
use crate::shared_values::{
    DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS, OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME,
    OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME, OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
    OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME, OVERLAY_SCENE_MIC_NOISE_FILTER_NAME,
    OVERLAY_SCENE_MIC_SOURCE_NAME, OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
    OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME, OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND,
    OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
};
use crate::state::state;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

pub const MIC_INPUT_NAME: &str = OVERLAY_SCENE_MIC_SOURCE_NAME;
pub const MIC_NOISE_FILTER_NAME: &str = OVERLAY_SCENE_MIC_NOISE_FILTER_NAME;
pub const NOISE_SUPPRESS_FILTER_KIND: &str = "noise_suppress_filter_v2";
pub const MIC_GATE_FILTER_NAME: &str = "ReplayKit Noise Gate";
pub const NOISE_GATE_FILTER_KIND: &str = "noise_gate_filter";
pub const NOISE_GATE_DEFAULT_OPEN_DB: f64 = -26.0;
pub const NOISE_GATE_DEFAULT_CLOSE_DB: f64 = -32.0;
pub const GATE_HYSTERESIS_DB: f64 = 5.0;
pub const GAIN_FILTER_KIND: &str = audio_volume::GAIN_FILTER_KIND;
pub const MIC_GAIN_FILTER_NAME: &str = audio_volume::MIC_FILTER_NAME;
pub const DESKTOP_GAIN_FILTER_NAME: &str = audio_volume::DESKTOP_FILTER_NAME;
pub const DISCORD_GAIN_FILTER_NAME: &str = audio_volume::DISCORD_FILTER_NAME;
pub const DESKTOP_AUDIO_INPUT_NAME: &str = OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME;
pub const DISCORD_AUDIO_INPUT_NAME: &str = OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME;

pub const MIC_SETTING_KEYS: &[&str] = &[
    "micDeviceId",
    "micVolume",
    "micNoiseSuppression",
    "micInputSensitivity",
];
pub const AUDIO_VOLUME_KEYS: &[&str] = &["desktopAudioVolume", "discordAudioVolume"];
pub const RECORDING_AUDIO_KEYS: &[&str] = &["recordingAudioMode", "recordingAudioApps"];

pub fn discord_audio_exes() -> &'static [&'static str] {
    DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS
}

pub fn desktop_audio_exclude_list() -> Vec<&'static str> {
    bridge::desktop_audio_exclude_list()
}

fn extend_strings(dst: &mut Vec<String>, val: Option<&Value>) {
    if let Some(arr) = val.and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                dst.push(s.to_string());
            }
        }
    }
}

pub fn same_program_list(live: Option<&Value>, wanted: Option<&Value>) -> bool {
    let to_set = |tok: Option<&Value>| -> HashSet<String> {
        tok.and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|e| {
                e.get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase()
            })
            .collect()
    };
    to_set(live) == to_set(wanted)
}

// stopping, applying and restarting the OBS outputs, and the desktop audio monitoring Share Preview turns on
pub fn new_inactive_output_state() -> Value {
    json!({ "ok": true, "wasActive": false })
}

// serialize stop-outputs -> SetVideoSettings -> restart-outputs to prevent OBS video graph deadlocks
pub fn apply_runtime_outputs_live(
    settings: &Value,
    preset: &Value,
    restart_obs: bool,
    apply_video_settings: bool,
    apply_replay_buffer_output: bool,
) -> Value {
    let _guard = state()
        .video_apply_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let wait_ms = {
        let last = state()
            .last_video_apply_done
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        last.and_then(|at| {
            let elapsed = at.elapsed();
            let gap = Duration::from_millis(2500);
            if elapsed < gap {
                Some(gap - elapsed)
            } else {
                None
            }
        })
    };
    if let Some(delay) = wait_ms {
        thread::sleep(delay);
    }
    let result = apply_runtime_outputs_live_inner(
        settings,
        preset,
        restart_obs,
        apply_video_settings,
        apply_replay_buffer_output,
    );
    *state()
        .last_video_apply_done
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    result
}

pub fn apply_runtime_outputs_live_inner(
    settings: &Value,
    preset: &Value,
    restart_obs: bool,
    apply_video_settings: bool,
    apply_replay_buffer_output: bool,
) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    let mut applied: Vec<String> = Vec::new();
    let stop_all_outputs = restart_obs || apply_video_settings;
    let mut record = new_inactive_output_state();
    let mut replay = new_inactive_output_state();

    if apply_video_settings && !restart_obs {
        let camera = obs_request::invoke("GetVirtualCamStatus", None, 3000);
        let active = camera
            .data
            .as_ref()
            .and_then(|d| d.get("outputActive"))
            .and_then(Value::as_bool);
        if !camera.ok || active != Some(false) {
            return json!({
                "applied": [],
                "warnings": [locales::message("settings.obsOutputsWereNotStoppedSafely", &[])],
            });
        }
    }

    if stop_all_outputs {
        record = schema::stop_obs_output_if_active("GetRecordStatus", "StopRecord");
        replay = schema::stop_obs_output_if_active("GetReplayBufferStatus", "StopReplayBuffer");
    } else if apply_replay_buffer_output {
        replay = schema::stop_obs_output_if_active("GetReplayBufferStatus", "StopReplayBuffer");
    }

    for st in [&record, &replay] {
        if let Some(w) = st.get("warning").and_then(Value::as_str)
            && !w.is_empty()
        {
            warnings.push(w.to_string());
        }
    }

    if record.get("ok").and_then(Value::as_bool) == Some(true)
        && replay.get("ok").and_then(Value::as_bool) == Some(true)
    {
        if apply_video_settings {
            let video = schema::set_video_settings_live(preset);
            if video.ok {
                schema::set_fractional_fps_profile(preset, &mut warnings);
                applied.push("OBS video format".into());
            } else {
                warnings.push(locales::message(
                    "settings.obsVideoSettingsWereSavedBut",
                    &[("error", video.message)],
                ));
            }
        }

        if apply_replay_buffer_output {
            let rb = schema::set_replay_buffer_output_live(settings, preset);
            if rb.ok {
                applied.push("OBS replay buffer output".into());
            } else {
                warnings.push(locales::message(
                    "settings.obsReplayBufferSettingsWereSaved",
                    &[("error", rb.message)],
                ));
            }
        }
    } else {
        warnings.push(locales::message("settings.obsOutputsWereNotStoppedSafely", &[]));
    }

    let outputs = [
        (&replay, "StartReplayBuffer", "replay buffer"),
        (&record, "StartRecord", "recording"),
    ];
    if restart_obs {
        for (st, _, label) in outputs {
            if st.get("ok").and_then(Value::as_bool) == Some(true)
                && st.get("wasActive").and_then(Value::as_bool) == Some(true)
            {
                applied.push(format!("{label} stopped for OBS restart"));
            }
        }
        return json!({ "applied": applied, "warnings": warnings });
    }

    for (st, req, label) in outputs {
        let r = schema::start_obs_output_if_needed(st, req);
        let r_warning = r.get("warning").and_then(Value::as_str).unwrap_or("");
        if r.get("ok").and_then(Value::as_bool) != Some(true) && !r_warning.is_empty() {
            warnings.push(r_warning.to_string());
        } else if st.get("wasActive").and_then(Value::as_bool) == Some(true) {
            applied.push(format!("{label} restarted"));
        }
    }

    json!({ "applied": applied, "warnings": warnings })
}

pub fn set_projector_monitoring_state(settings: &Value, enabled: bool) -> Value {
    let mut device_capture = schema::uses_output_device_recording(settings);
    if !device_capture {
        let current = get_desktop_audio_capture_settings();
        if !current.ok {
            return json!({ "ok": false, "applied": [], "message": current.message });
        }
        let Some(input_settings) = current
            .data
            .as_ref()
            .and_then(|d| d.get("inputSettings"))
            .filter(|v| v.is_object())
        else {
            return json!({
                "ok": false,
                "applied": [],
                "message": locales::message("settings.obsDidNotReturnDesktopAudio", &[]),
            });
        };
        device_capture = captures_output_device(Some(input_settings));
    }
    if device_capture {
        return set_desktop_audio_mixer_state(
            DESKTOP_AUDIO_INPUT_NAME,
            "OBS_MONITORING_TYPE_NONE",
            false,
        );
    }

    let monitor_type = if enabled {
        "OBS_MONITORING_TYPE_MONITOR_AND_OUTPUT"
    } else {
        "OBS_MONITORING_TYPE_NONE"
    };
    if monitor_type == "OBS_MONITORING_TYPE_NONE" {
        return set_desktop_audio_mixer_state(DESKTOP_AUDIO_INPUT_NAME, monitor_type, true);
    }

    let render_device = bridge::get_obs_stream_audio_render_device();
    if !render_device.ok {
        return json!({ "ok": false, "applied": [], "message": render_device.message });
    }

    let monitor_device = obs_config::set_obs_monitoring_device(&render_device.id, &render_device.name);
    if monitor_device.get("ok").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": false, "applied": [], "message": monitor_device["message"] });
    }

    let mut applied = Vec::new();
    extend_strings(&mut applied, monitor_device.get("applied"));
    let mixer = set_desktop_audio_mixer_state(DESKTOP_AUDIO_INPUT_NAME, monitor_type, true);
    if mixer.get("ok").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": false, "applied": applied, "message": mixer["message"] });
    }
    extend_strings(&mut applied, mixer.get("applied"));
    // OBS opens its stream on the cable a moment after monitoring turns on
    for _ in 0..4 {
        if discord::share_cable_mute::unmute_obs(&render_device.id) > 0 {
            applied.push("OBS unmuted on the share cable".into());
            break;
        }
        thread::sleep(Duration::from_millis(150));
    }
    json!({ "ok": true, "applied": applied, "message": "" })
}

// desktop audio mixer: retry until OBS reports the requested monitor type or mute state
pub fn set_desktop_audio_mixer_state(
    input_name: &str,
    monitor_type: &str,
    ensure_unmuted: bool,
) -> Value {
    let mut applied: Vec<String> = Vec::new();
    let target_is_off = monitor_type == "OBS_MONITORING_TYPE_NONE";

    let mut last_monitor_message = String::new();
    let mut monitor_ready = false;
    let mut monitor_changed = false;
    for attempt in 1..=6u64 {
        let actual_before = get_input_monitor_type_value(input_name);
        if actual_before.get("ok").and_then(Value::as_bool) == Some(true)
            && actual_before.get("value").and_then(Value::as_str) == Some(monitor_type)
        {
            monitor_ready = true;
            break;
        }

        monitor_changed = true;
        let monitor = set_input_monitor_type_raw(input_name, monitor_type);
        if monitor.get("ok").and_then(Value::as_bool) != Some(true) {
            last_monitor_message = monitor
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            thread::sleep(Duration::from_millis((150 * attempt).min(1000)));
            continue;
        }

        thread::sleep(Duration::from_millis((150 * attempt).min(1000)));
        let actual_after = get_input_monitor_type_value(input_name);
        if actual_after.get("ok").and_then(Value::as_bool) == Some(true)
            && actual_after.get("value").and_then(Value::as_str) == Some(monitor_type)
        {
            monitor_ready = true;
            break;
        }
        last_monitor_message = if actual_after.get("ok").and_then(Value::as_bool) == Some(true) {
            locales::message(
                "settings.obsReportedValueInstead",
                &[
                    (
                        "actual",
                        actual_after
                            .get("value")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ),
                    ("wanted", monitor_type.to_string()),
                ],
            )
        } else {
            actual_after
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
    }
    if !monitor_ready {
        return json!({
            "ok": false,
            "applied": applied,
            "message": locales::message(
                "settings.obsDidNotReportTheRequested",
                &[("error", last_monitor_message)],
            ),
        });
    }

    if !ensure_unmuted || target_is_off {
        return json!({ "ok": true, "applied": ["desktop audio monitor off"], "message": "" });
    }
    if !monitor_changed {
        return json!({ "ok": true, "applied": ["desktop audio monitor on"], "message": "" });
    }

    let unmute = set_input_mute_state(input_name, false, 6);
    if unmute.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = unmute.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "applied": applied,
            "message": locales::message(
                "settings.monitorStateChangedButDesktopAudio",
                &[("error", err)],
            ),
        });
    }

    applied.push("desktop audio unmuted".into());
    let refresh = refresh_desktop_audio_mixer_icon_state(input_name, monitor_type);
    if refresh.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = refresh.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "applied": applied,
            "message": locales::message(
                "settings.monitorStateChangedButTheObs",
                &[("error", err)],
            ),
        });
    }
    extend_strings(&mut applied, refresh.get("applied"));
    applied.push(if target_is_off {
        "desktop audio monitor off".into()
    } else {
        "desktop audio monitor on".into()
    });
    json!({ "ok": true, "applied": applied, "message": "" })
}

pub fn set_input_monitor_type_raw(input_name: &str, monitor_type: &str) -> Value {
    let result = obs_request::invoke(
        "SetInputAudioMonitorType",
        Some(&json!({ "inputName": input_name, "monitorType": monitor_type })),
        3000,
    );
    if result.ok {
        json!({ "ok": true, "message": "" })
    } else {
        json!({ "ok": false, "message": result.message })
    }
}

pub fn set_input_mute_raw(input_name: &str, muted: bool) -> Value {
    let result = obs_request::invoke(
        "SetInputMute",
        Some(&json!({ "inputName": input_name, "inputMuted": muted })),
        3000,
    );
    if result.ok {
        json!({ "ok": true, "message": "" })
    } else {
        json!({ "ok": false, "message": result.message })
    }
}

pub fn set_input_mute_state(input_name: &str, muted: bool, max_attempts: i32) -> Value {
    let attempts = max_attempts.clamp(1, 10) as u64;
    let mut last_message = String::new();
    for attempt in 1..=attempts {
        if test_input_mute_state(input_name, muted) {
            return json!({ "ok": true, "message": "" });
        }
        let result = set_input_mute_raw(input_name, muted);
        if result.get("ok").and_then(Value::as_bool) != Some(true) {
            last_message = result
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            thread::sleep(Duration::from_millis((150 * attempt).min(1000)));
            continue;
        }
        thread::sleep(Duration::from_millis((150 * attempt).min(1000)));
        if test_input_mute_state(input_name, muted) {
            return json!({ "ok": true, "message": "" });
        }
        last_message = locales::message("settings.obsDidNotReportMuteState", &[]);
    }
    json!({ "ok": false, "message": last_message })
}

pub fn refresh_desktop_audio_mixer_icon_state(input_name: &str, monitor_type: &str) -> Value {
    let mut applied: Vec<String> = Vec::new();
    let monitor = set_input_monitor_type_raw(input_name, monitor_type);
    if monitor.get("ok").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": false, "applied": applied, "message": monitor["message"] });
    }

    if monitor_type == "OBS_MONITORING_TYPE_NONE" {
        let mute = set_input_mute_raw(input_name, true);
        if mute.get("ok").and_then(Value::as_bool) != Some(true) {
            return json!({ "ok": false, "applied": applied, "message": mute["message"] });
        }
        thread::sleep(Duration::from_millis(40));
    }

    let unmute = set_input_mute_raw(input_name, false);
    if unmute.get("ok").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": false, "applied": applied, "message": unmute["message"] });
    }

    thread::sleep(Duration::from_millis(40));
    let monitor2 = set_input_monitor_type_raw(input_name, monitor_type);
    if monitor2.get("ok").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": false, "applied": applied, "message": monitor2["message"] });
    }

    for attempt in 1..=4u64 {
        thread::sleep(Duration::from_millis((50 * attempt).min(300)));
        let actual = get_input_monitor_type_value(input_name);
        if actual.get("ok").and_then(Value::as_bool) == Some(true)
            && actual.get("value").and_then(Value::as_str) == Some(monitor_type)
            && test_input_mute_state(input_name, false)
        {
            applied.push("desktop audio mixer icon refreshed".into());
            return json!({ "ok": true, "applied": applied, "message": "" });
        }
    }

    json!({
        "ok": false,
        "applied": applied,
        "message": locales::message("settings.obsDidNotReportTheRefreshed", &[]),
    })
}

pub fn get_input_monitor_type_value(input_name: &str) -> Value {
    let verify = obs_request::invoke(
        "GetInputAudioMonitorType",
        Some(&json!({ "inputName": input_name })),
        3000,
    );
    if !verify.ok {
        return json!({ "ok": false, "value": "", "message": verify.message });
    }
    if let Some(m) = verify
        .data
        .as_ref()
        .and_then(|d| d.get("monitorType"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return json!({ "ok": true, "value": m, "message": "" });
    }
    if let Some(m) = verify
        .data
        .as_ref()
        .and_then(|d| d.get("inputAudioMonitorType"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return json!({ "ok": true, "value": m, "message": "" });
    }
    json!({
        "ok": false,
        "value": "",
        "message": locales::message("settings.obsDidNotReturnAnInput", &[]),
    })
}

pub fn test_input_mute_state(input_name: &str, expected: bool) -> bool {
    let verify = obs_request::invoke(
        "GetInputMute",
        Some(&json!({ "inputName": input_name })),
        3000,
    );
    if !verify.ok {
        return false;
    }
    verify
        .data
        .as_ref()
        .and_then(|d| d.get("inputMuted"))
        .and_then(Value::as_bool)
        == Some(expected)
}

fn set_desktop_audio_capture_settings_object(settings_obj: &mut Map<String, Value>, settings: &Value) {
    let mode = if settings.get("recordingAudioMode").and_then(Value::as_str) == Some("specific") {
        "specific"
    } else {
        "all"
    };
    let output_device = schema::uses_output_device_recording(settings);
    let (list, exclude) = audio::build_capture_list(
        mode,
        settings.get("recordingAudioApps").and_then(Value::as_object),
    );
    settings_obj.insert("mode".into(), json!("session"));
    settings_obj.insert("executable_list".into(), Value::Array(list));
    settings_obj.insert("exclude".into(), Value::Bool(exclude));
    settings_obj.insert("output_device".into(), Value::Bool(output_device));
    settings_obj.insert(
        "device_id".into(),
        Value::String(if output_device { "default".into() } else { String::new() }),
    );
}

pub fn captures_output_device(input_settings: Option<&Value>) -> bool {
    input_settings
        .and_then(|s| s.get("output_device"))
        .and_then(Value::as_bool)
        == Some(true)
}

pub fn get_desktop_audio_capture_settings() -> ObsResult {
    obs_request::invoke(
        "GetInputSettings",
        Some(&json!({ "inputName": DESKTOP_AUDIO_INPUT_NAME })),
        3000,
    )
}

fn obs_err(msg: String) -> ObsResult {
    ObsResult {
        ok: false,
        unavailable: false,
        request_type: String::new(),
        code: 0,
        message: msg,
        data: None,
    }
}

fn obs_ok() -> ObsResult {
    ObsResult {
        ok: true,
        unavailable: false,
        request_type: String::new(),
        code: 0,
        message: String::new(),
        data: None,
    }
}

fn set_desktop_audio_capture_settings_live(settings: &Value, current: ObsResult) -> ObsResult {
    if !current.ok {
        return current;
    }
    let Some(live) = current
        .data
        .as_ref()
        .and_then(|d| d.get("inputSettings"))
        .filter(|v| v.is_object())
    else {
        return obs_err(locales::message("settings.obsDidNotReturnDesktopAudio", &[]));
    };
    let output_device = schema::uses_output_device_recording(settings);
    let was_output_device = captures_output_device(Some(live));
    if output_device {
        if current
            .data
            .as_ref()
            .and_then(|d| d.get("inputKind"))
            .and_then(Value::as_str)
            != Some("audio_capture")
        {
            return obs_err(locales::message("settings.desktopAudioIsNotTheReplaykit", &[]));
        }
        let monitor = set_desktop_audio_mixer_state(
            DESKTOP_AUDIO_INPUT_NAME,
            "OBS_MONITORING_TYPE_NONE",
            false,
        );
        if monitor.get("ok").and_then(Value::as_bool) != Some(true) {
            return obs_err(
                monitor
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
        }
        let discord_res = set_audio_source_mixers_live(DISCORD_AUDIO_INPUT_NAME, 0);
        if !discord_res.ok && discord_res.code != 600 {
            return discord_res;
        }
    }

    let mut input_settings = Map::new();
    set_desktop_audio_capture_settings_object(&mut input_settings, settings);
    let live_dev = live.get("device_id").and_then(Value::as_str).unwrap_or("");
    let want_dev = input_settings
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let live_mode = live.get("mode").and_then(Value::as_str).unwrap_or("");
    let live_excl = live.get("exclude").and_then(Value::as_bool);
    let want_excl = input_settings.get("exclude").and_then(Value::as_bool);
    if output_device != was_output_device
        || live_dev != want_dev
        || live_mode != "session"
        || live_excl != want_excl
        || !same_program_list(live.get("executable_list"), input_settings.get("executable_list"))
    {
        let set = obs_request::invoke(
            "SetInputSettings",
            Some(&json!({
                "inputName": DESKTOP_AUDIO_INPUT_NAME,
                "inputSettings": Value::Object(input_settings),
                "overlay": true,
            })),
            3000,
        );
        if !set.ok {
            return set;
        }
    }

    if output_device {
        obs_ok()
    } else {
        restore_discord_audio_tracks(settings, was_output_device)
    }
}

pub fn set_share_mode_scene_file(monitoring_type: i32) -> Value {
    let run = (|| -> Result<bool, String> {
        let path = scene_json::get_scene_collection_path()?;
        if !path.is_file() {
            return Ok(false);
        }
        let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let mut data: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
            .map_err(|e| e.to_string())?;
        let Some(sources) = data.get_mut("sources").and_then(Value::as_array_mut) else {
            return Ok(false);
        };
        let mut changed = false;
        for src in sources.iter_mut() {
            let Some(sobj) = src.as_object_mut() else {
                continue;
            };
            if sobj.get("name").and_then(Value::as_str) != Some(DESKTOP_AUDIO_INPUT_NAME)
                || captures_output_device(sobj.get("settings"))
            {
                continue;
            }
            let current = sobj.get("monitoring_type").and_then(Value::as_i64).unwrap_or(-1) as i32;
            if current != monitoring_type {
                sobj.insert("monitoring_type".into(), json!(monitoring_type));
                changed = true;
            }
            let monitoring_enabled = monitoring_type != 0;
            if sobj.get("monitoring_enabled").and_then(Value::as_bool) != Some(monitoring_enabled) {
                sobj.insert("monitoring_enabled".into(), Value::Bool(monitoring_enabled));
                changed = true;
            }
        }
        if changed {
            let pretty = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?;
            config::write_utf8(&path, &pretty).map_err(|e| e.to_string())?;
        }
        Ok(changed)
    })();
    match run {
        Ok(changed) => json!({ "ok": true, "changed": changed }),
        Err(msg) => json!({ "ok": false, "changed": false, "message": msg }),
    }
}

pub fn apply_discord_output_live(settings: &Value) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    let mut applied: Vec<String> = Vec::new();
    let mut message = String::new();
    let screenshare_enabled = schema::test_discord_screenshare_enabled(settings);
    let share_enabled = screenshare_enabled
        && settings
            .get("discord_projector_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if !screenshare_enabled {
        applied.push("Discord screenshare support disabled".into());
    }

    let capture = apply_recording_audio_live(settings, None);
    extend_strings(&mut applied, capture.get("applied"));
    extend_strings(&mut warnings, capture.get("warnings"));

    let mixer = set_projector_monitoring_state(
        settings,
        share_enabled && !discord::discord_stream_held(),
    );
    if mixer.get("ok").and_then(Value::as_bool) == Some(true) {
        extend_strings(&mut applied, mixer.get("applied"));
        if !schema::uses_output_device_recording(settings)
            && capture.get("liveApplied").and_then(Value::as_bool) == Some(true)
        {
            let scene_file = set_share_mode_scene_file(if share_enabled { 2 } else { 0 });
            if scene_file.get("ok").and_then(Value::as_bool) != Some(true) {
                let err = scene_file
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                warnings.push(locales::message(
                    "settings.desktopAudioMonitoringWasAppliedLive",
                    &[("error", err)],
                ));
            } else if scene_file.get("changed").and_then(Value::as_bool) == Some(true) {
                applied.push("desktop audio monitor state saved".into());
            }
        }
    } else {
        let err = mixer
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        message = locales::message(
            "settings.desktopAudioMonitoringStateCouldNot",
            &[("error", err)],
        );
        warnings.push(locales::message(
            "settings.discordOutputModeWasSavedBut",
            &[("message", message.clone())],
        ));
    }

    discord::discord_projector_stop_share_bridge();
    let projector = if share_enabled {
        discord::discord_projector_repark(Some(settings), "")
    } else {
        discord::discord_projector_disable(Some(settings), "")
    };
    if projector.get("ok").and_then(Value::as_bool) == Some(true) {
        extend_strings(&mut applied, projector.get("applied"));
    } else {
        let err = projector
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let warning = if share_enabled {
            locales::message("settings.obsProjectorWasNotReadyError", &[("error", err)])
        } else {
            locales::message("settings.sharePreviewCouldNotBeDisabled", &[("error", err)])
        };
        if message.is_empty() {
            message = warning.clone();
        }
        warnings.push(warning);
    }
    extend_strings(&mut warnings, projector.get("warnings"));
    json!({
        "ok": message.is_empty(),
        "message": message,
        "applied": applied,
        "warnings": warnings,
        "restartRequired": false,
        "restartReason": "",
    })
}

pub fn set_share_preview_enabled(enabled: bool) -> Value {
    store::with_gate(|| {
        let previous = schema::read_settings();
        let mut settings = previous.clone();
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("discord_output_mode".into(), json!("projector"));
            obj.insert("shareMode".into(), json!("projector"));
        }
        if enabled && !schema::test_discord_screenshare_enabled(&settings) {
            if let Some(obj) = settings.as_object_mut() {
                obj.insert("discord_projector_enabled".into(), Value::Bool(false));
            }
            settings = schema::normalize(&settings);
            schema::write_settings(&settings);
            let live = apply_discord_output_live(&settings);
            let mut warnings = Vec::new();
            extend_strings(&mut warnings, live.get("warnings"));
            warnings.push(locales::message(
                "settings.discordScreenshareSupportIsDisabledIn",
                &[],
            ));
            return json!({
                "ok": true,
                "enabled": false,
                "available": false,
                "settings": settings,
                "applied": live["applied"],
                "warnings": warnings,
                "message": "",
                "restartRequired": false,
                "restartReason": "",
            });
        }
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("discord_projector_enabled".into(), Value::Bool(enabled));
        }
        settings = schema::normalize(&settings);
        schema::write_settings(&settings);
        let live_result = apply_discord_output_live(&settings);
        let available = schema::test_discord_screenshare_enabled(&settings);
        let final_enabled = available
            && settings
                .get("discord_projector_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let mut warnings = Vec::new();
        extend_strings(&mut warnings, live_result.get("warnings"));
        if live_result.get("ok").and_then(Value::as_bool) != Some(true)
            && let Some(msg) = live_result.get("message").and_then(Value::as_str)
        {
            warnings.push(msg.to_string());
        }
        json!({
            "ok": true,
            "enabled": final_enabled,
            "available": available,
            "settings": settings,
            "applied": live_result["applied"],
            "warnings": warnings,
            "message": "",
            "restartRequired": false,
            "restartReason": "",
        })
    })
}

pub fn get_share_preview_flags() -> Value {
    let settings = schema::read_settings();
    let available = schema::test_discord_screenshare_enabled(&settings);
    let enabled = available
        && settings.get("discord_output_mode").and_then(Value::as_str) == Some("projector")
        && settings
            .get("discord_projector_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    json!({ "ok": true, "available": available, "enabled": enabled })
}

pub fn get_share_preview_state(repair_monitoring: bool) -> Value {
    let settings = schema::read_settings();
    let available = schema::test_discord_screenshare_enabled(&settings);
    let enabled = available
        && settings.get("discord_output_mode").and_then(Value::as_str) == Some("projector")
        && settings
            .get("discord_projector_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let input_name = DESKTOP_AUDIO_INPUT_NAME;
    let mut warnings: Vec<String> = Vec::new();
    let mut device_capture = schema::uses_output_device_recording(&settings);
    if !device_capture {
        let capture = get_desktop_audio_capture_settings();
        if let Some(is_obj) = capture
            .data
            .as_ref()
            .and_then(|d| d.get("inputSettings"))
            .filter(|v| v.is_object())
        {
            device_capture = captures_output_device(Some(is_obj));
        } else {
            device_capture = true;
            warnings.push(locales::message(
                "settings.couldNotReadDesktopAudioCapture",
                &[("error", capture.message)],
            ));
        }
    }
    let monitored = enabled && !discord::discord_stream_held();
    let desired_monitor_type = if monitored && !device_capture {
        "OBS_MONITORING_TYPE_MONITOR_AND_OUTPUT"
    } else {
        "OBS_MONITORING_TYPE_NONE"
    };
    let mut repaired = false;

    let mut actual = get_input_monitor_type_value(input_name);
    let mut actual_monitor_type = if actual.get("ok").and_then(Value::as_bool) == Some(true) {
        actual
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    };
    if actual.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = actual
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        warnings.push(locales::message(
            "settings.couldNotReadDesktopAudioMonitor",
            &[("error", err)],
        ));
    }

    let mut mute = obs_request::invoke(
        "GetInputMute",
        Some(&json!({ "inputName": input_name })),
        3000,
    );
    let mut mute_ok = mute.ok;
    let mut input_muted: Option<bool> = if mute_ok {
        Some(
            mute.data
                .as_ref()
                .and_then(|d| d.get("inputMuted"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    } else {
        warnings.push(locales::message(
            "settings.couldNotReadDesktopAudioMute",
            &[("error", mute.message.clone())],
        ));
        None
    };

    let mut synced = actual.get("ok").and_then(Value::as_bool) == Some(true)
        && actual_monitor_type == desired_monitor_type
        && (device_capture || (mute_ok && input_muted != Some(true)));
    if enabled && !device_capture && repair_monitoring && discord::discord_projector_clear_cable_mute() > 0 {
        repaired = true;
    }
    if repair_monitoring && !synced {
        let repair = set_projector_monitoring_state(&settings, monitored);
        if repair.get("ok").and_then(Value::as_bool) == Some(true) {
            repaired = true;
            actual = get_input_monitor_type_value(input_name);
            actual_monitor_type = if actual.get("ok").and_then(Value::as_bool) == Some(true) {
                actual
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            } else {
                String::new()
            };
            mute = obs_request::invoke(
                "GetInputMute",
                Some(&json!({ "inputName": input_name })),
                3000,
            );
            mute_ok = mute.ok;
            input_muted = if mute_ok {
                Some(
                    mute.data
                        .as_ref()
                        .and_then(|d| d.get("inputMuted"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
            } else {
                None
            };
            synced = actual.get("ok").and_then(Value::as_bool) == Some(true)
                && actual_monitor_type == desired_monitor_type
                && (device_capture || (mute_ok && input_muted != Some(true)));
        } else {
            let err = repair
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            warnings.push(locales::message(
                "settings.couldNotRepairDesktopAudioMonitoring",
                &[("error", err)],
            ));
        }
    }

    json!({
        "ok": true,
        "enabled": enabled,
        "available": available,
        "settings": settings,
        "monitoring": {
            "inputName": input_name,
            "desiredMonitorType": desired_monitor_type,
            "actualMonitorType": actual_monitor_type,
            "actualReadOk": actual.get("ok").and_then(Value::as_bool).unwrap_or(false),
            "inputMuted": input_muted,
            "muteReadOk": mute_ok,
            "synced": synced,
            "repaired": repaired,
        },
        "warnings": warnings,
    })
}

// motion blur filter on a running OBS
pub fn test_shaderfilter_plugin_installed() -> bool {
    let root = scene_json::get_obs_install_root();
    let dll = root.join("obs-plugins").join("64bit").join("obs-shaderfilter.dll");
    dll.is_file() && Path::new(&scene_json::shaderfilter_motion_blur_path()).is_file()
}

pub fn get_motion_blur_live_filter_name(filters: &[Value]) -> String {
    for filter in filters {
        let name = filter.get("filterName").and_then(Value::as_str).unwrap_or("");
        if name.trim().is_empty() {
            continue;
        }
        if name == OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME {
            return name.to_string();
        }
        let kind = filter.get("filterKind").and_then(Value::as_str).unwrap_or("");
        if kind == OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND {
            let shader = filter
                .get("filterSettings")
                .and_then(|s| s.get("shader_file_name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if scene_json::is_motion_blur_shader_file(shader) {
                return name.to_string();
            }
        }
    }
    String::new()
}

pub fn get_retired_motion_blur_live_filter_names(filters: &[Value]) -> Vec<String> {
    let mut names = Vec::new();
    for filter in filters {
        let name = filter.get("filterName").and_then(Value::as_str).unwrap_or("");
        let kind = filter.get("filterKind").and_then(Value::as_str).unwrap_or("");
        if !name.is_empty() && kind == OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND {
            names.push(name.to_string());
        }
    }
    names
}

pub fn apply_motion_blur_live(settings: &Value) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    let mut applied: Vec<String> = Vec::new();
    let enabled = settings
        .get("motionBlurEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let strength = scene_json::motion_blur_strength(settings);
    let filter_name = OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME;
    let source_names = [
        OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
        OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
    ];

    if enabled && !test_shaderfilter_plugin_installed() {
        warnings.push(locales::message("settings.motionBlurWasSavedButObs", &[]));
        return json!({ "applied": applied, "warnings": warnings });
    }

    for source_name in source_names {
        let list = obs_request::invoke(
            "GetSourceFilterList",
            Some(&json!({ "sourceName": source_name })),
            3000,
        );
        if !list.ok {
            warnings.push(locales::message(
                "settings.motionBlurWasSavedButSourcename",
                &[
                    ("sourceName", source_name.to_string()),
                    ("error", list.message),
                ],
            ));
            continue;
        }
        let filters = list
            .data
            .as_ref()
            .and_then(|d| d.get("filters").or_else(|| d.get("sourceFilters")))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for retired_name in get_retired_motion_blur_live_filter_names(&filters) {
            let rm = obs_request::invoke(
                "RemoveSourceFilter",
                Some(&json!({ "sourceName": source_name, "filterName": retired_name })),
                3000,
            );
            if !rm.ok {
                warnings.push(locales::message(
                    "settings.couldNotRemoveRetiredSourcenameComposite",
                    &[("sourceName", source_name.to_string()), ("error", rm.message)],
                ));
            }
        }
        let mut existing_filter_name = get_motion_blur_live_filter_name(&filters);

        if enabled {
            if !existing_filter_name.trim().is_empty() {
                let set = obs_request::invoke(
                    "SetSourceFilterSettings",
                    Some(&json!({
                        "sourceName": source_name,
                        "filterName": existing_filter_name,
                        "filterSettings": scene_json::motion_blur_filter_settings_live(strength),
                        "overlay": false,
                    })),
                    3000,
                );
                if !set.ok {
                    warnings.push(locales::message(
                        "settings.couldNotUpdateSourcenameMotionBlur",
                        &[("sourceName", source_name.to_string()), ("error", set.message)],
                    ));
                    continue;
                }
            } else {
                let create = obs_request::invoke(
                    "CreateSourceFilter",
                    Some(&json!({
                        "sourceName": source_name,
                        "filterName": filter_name,
                        "filterKind": OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
                        "filterSettings": scene_json::motion_blur_filter_settings_live(strength),
                    })),
                    3000,
                );
                if !create.ok {
                    warnings.push(locales::message(
                        "settings.couldNotCreateSourcenameMotionBlur",
                        &[
                            ("sourceName", source_name.to_string()),
                            ("error", create.message),
                        ],
                    ));
                    continue;
                }
                existing_filter_name = filter_name.to_string();
            }
            let enable = obs_request::invoke(
                "SetSourceFilterEnabled",
                Some(&json!({
                    "sourceName": source_name,
                    "filterName": existing_filter_name,
                    "filterEnabled": true,
                })),
                3000,
            );
            if enable.ok {
                applied.push(format!("{source_name} motion blur on"));
            } else {
                warnings.push(locales::message(
                    "settings.couldNotEnableSourcenameMotionBlur",
                    &[
                        ("sourceName", source_name.to_string()),
                        ("error", enable.message),
                    ],
                ));
            }
        } else if !existing_filter_name.trim().is_empty() {
            let remove = obs_request::invoke(
                "RemoveSourceFilter",
                Some(&json!({
                    "sourceName": source_name,
                    "filterName": existing_filter_name,
                })),
                3000,
            );
            if remove.ok {
                applied.push(format!("{source_name} motion blur off"));
            } else {
                warnings.push(locales::message(
                    "settings.couldNotRemoveSourcenameMotionBlur",
                    &[
                        ("sourceName", source_name.to_string()),
                        ("error", remove.message),
                    ],
                ));
            }
        }
    }

    json!({ "applied": applied, "warnings": warnings })
}

// microphone input and audio gain filters
pub fn find_gain_filter<'a>(filters: &'a [Value], filter_name: &str) -> Option<&'a Value> {
    filters.iter().find(|f| {
        f.get("filterKind").and_then(Value::as_str) == Some(GAIN_FILTER_KIND)
            && f.get("filterName").and_then(Value::as_str) == Some(filter_name)
    })
}

pub fn gain_volume_from_filters(filters: &[Value], filter_name: &str) -> i32 {
    let Some(gain) = find_gain_filter(filters, filter_name) else {
        return 100;
    };
    let db = gain
        .get("filterSettings")
        .and_then(|s| s.get("db"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    audio_volume::from_db(db).unwrap_or(100)
}

pub fn read_gain_volume_live(source_name: &str, filter_name: &str) -> Option<i32> {
    let list = overlay_live::get_source_filter_list_live(source_name);
    if list.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let filters = list.get("filters").and_then(Value::as_array)?;
    Some(gain_volume_from_filters(filters, filter_name))
}

pub fn apply_gain_volume_live(
    source_name: &str,
    filter_name: &str,
    label: &str,
    volume_percent: i32,
    applied: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let list = overlay_live::get_source_filter_list_live(source_name);
    if list.get("ok").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let filters = list
        .get("filters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let existing = find_gain_filter(&filters, filter_name);
    let current = existing
        .and_then(|e| e.get("filterSettings"))
        .and_then(Value::as_object);
    if existing.is_none() && volume_percent == 100 {
        return;
    }

    let mut input_level = 1.0;
    if volume_percent == 0 || current.and_then(|c| c.get(audio_volume::SAVED_LEVEL)).is_some() {
        let volume = obs_request::invoke(
            "GetInputVolume",
            Some(&json!({ "inputName": source_name })),
            3000,
        );
        if !volume.ok {
            warnings.push(locales::message(
                "settings.couldNotReadTheLabelError",
                &[("label", label.to_string()), ("error", volume.message)],
            ));
            return;
        }
        match audio_volume::level(volume.data.as_ref().and_then(|d| d.get("inputVolumeMul"))) {
            Ok(lvl) => input_level = lvl,
            Err(err) => {
                warnings.push(locales::message(
                    "settings.couldNotReadTheLabelError",
                    &[("label", label.to_string()), ("error", err)],
                ));
                return;
            }
        }
    }

    let (next, output_level) = match audio_volume::prepare(current, volume_percent, input_level) {
        Ok(pair) => pair,
        Err(err) => {
            warnings.push(locales::message(
                "settings.couldNotSetTheLabelError",
                &[("label", label.to_string()), ("error", err)],
            ));
            return;
        }
    };
    let level_changed = input_level != output_level;
    let set_level = |warnings: &mut Vec<String>| -> bool {
        if !level_changed {
            return true;
        }
        let result = obs_request::invoke(
            "SetInputVolume",
            Some(&json!({ "inputName": source_name, "inputVolumeMul": output_level })),
            3000,
        );
        if !result.ok {
            warnings.push(locales::message(
                "settings.couldNotSetTheLabelError",
                &[("label", label.to_string()), ("error", result.message)],
            ));
        }
        result.ok
    };

    // restore before removing the saved fader level so a failed request can be retried safely
    if volume_percent > 0 && !set_level(warnings) {
        return;
    }
    let filter_changed = current.is_none_or(|c| c != &next);
    if existing.is_none() {
        let create = obs_request::invoke(
            "CreateSourceFilter",
            Some(&json!({
                "sourceName": source_name,
                "filterName": filter_name,
                "filterKind": GAIN_FILTER_KIND,
                "filterSettings": Value::Object(next),
            })),
            3000,
        );
        if !create.ok {
            warnings.push(locales::message(
                "settings.couldNotSetTheLabelError",
                &[("label", label.to_string()), ("error", create.message)],
            ));
            return;
        }
        let mv = obs_request::invoke(
            "SetSourceFilterIndex",
            Some(&json!({
                "sourceName": source_name,
                "filterName": filter_name,
                "filterIndex": filters.len(),
            })),
            3000,
        );
        if !mv.ok {
            warnings.push(locales::message(
                "settings.theLabelWasSetButThe",
                &[("label", label.to_string()), ("error", mv.message)],
            ));
        }
    } else if filter_changed {
        let set = obs_request::invoke(
            "SetSourceFilterSettings",
            Some(&json!({
                "sourceName": source_name,
                "filterName": filter_name,
                "filterSettings": Value::Object(next),
                "overlay": false,
            })),
            3000,
        );
        if !set.ok {
            warnings.push(locales::message(
                "settings.couldNotSetTheLabelError",
                &[("label", label.to_string()), ("error", set.message)],
            ));
            return;
        }
    }
    if volume_percent == 0 && !set_level(warnings) {
        return;
    }
    if filter_changed || level_changed {
        applied.push(label.to_string());
    }
}

pub fn audio_volume_keys_changed(previous: &Value, settings: &Value) -> bool {
    AUDIO_VOLUME_KEYS
        .iter()
        .any(|k| previous.get(*k) != settings.get(*k))
}

pub fn test_only_audio_volumes_changed(previous: &Value, settings: &Value) -> bool {
    let defaults = schema::get_default_settings();
    if let Some(obj) = defaults.as_object() {
        for key in obj.keys() {
            if AUDIO_VOLUME_KEYS.contains(&key.as_str()) {
                continue;
            }
            if previous.get(key) != settings.get(key) {
                return false;
            }
        }
    }
    audio_volume_keys_changed(previous, settings)
}

pub fn recording_audio_keys_changed(previous: &Value, settings: &Value) -> bool {
    RECORDING_AUDIO_KEYS
        .iter()
        .any(|k| previous.get(*k) != settings.get(*k))
}

pub fn test_only_recording_audio_changed(previous: &Value, settings: &Value) -> bool {
    let defaults = schema::get_default_settings();
    if let Some(obj) = defaults.as_object() {
        for key in obj.keys() {
            if RECORDING_AUDIO_KEYS.contains(&key.as_str()) {
                continue;
            }
            if previous.get(key) != settings.get(key) {
                return false;
            }
        }
    }
    recording_audio_keys_changed(previous, settings)
}

pub fn apply_recording_audio_live(settings: &Value, current: Option<ObsResult>) -> Value {
    let mut applied: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let live = set_desktop_audio_capture_settings_live(
        settings,
        current.unwrap_or_else(get_desktop_audio_capture_settings),
    );
    if live.ok {
        applied.push("recording audio".into());
    } else {
        warnings.push(locales::message(
            "settings.obsCouldNotApplyRecordingAudio",
            &[("error", live.message)],
        ));
    }
    let file = set_desktop_audio_capture_in_scene_file(settings);
    if file.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = file
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        warnings.push(locales::message(
            "settings.theSceneFileCouldNotBe",
            &[("error", err)],
        ));
    }
    json!({ "liveApplied": live.ok, "applied": applied, "warnings": warnings })
}

pub fn rec_tracks_value(settings: &Value) -> &'static str {
    if settings
        .get("recordingSeparateAudioTracks")
        .and_then(Value::as_bool)
        .unwrap_or(schema::DEFAULT_SEPARATE_AUDIO_TRACKS)
    {
        "15"
    } else {
        "1"
    }
}

pub fn audio_source_mixers(input_name: &str, settings: &Value) -> i32 {
    const TRACK1: i32 = 1;
    const TRACK2: i32 = 2;
    const TRACK3: i32 = 4;
    const TRACK4: i32 = 8;
    if input_name == DISCORD_AUDIO_INPUT_NAME && schema::uses_output_device_recording(settings) {
        return 0;
    }
    let separate = settings
        .get("recordingSeparateAudioTracks")
        .and_then(Value::as_bool)
        .unwrap_or(schema::DEFAULT_SEPARATE_AUDIO_TRACKS);
    if !separate {
        return 63;
    }
    if input_name == DESKTOP_AUDIO_INPUT_NAME {
        return TRACK1 | TRACK2;
    }
    if input_name == DISCORD_AUDIO_INPUT_NAME {
        return TRACK1 | TRACK3;
    }
    if input_name == MIC_INPUT_NAME {
        return TRACK1 | TRACK4;
    }
    63
}

fn set_audio_source_mixers_live(input_name: &str, mixers: i32) -> ObsResult {
    let mut tracks = Map::new();
    for i in 0..6 {
        tracks.insert((i + 1).to_string(), Value::Bool((mixers & (1 << i)) != 0));
    }
    obs_request::invoke(
        "SetInputAudioTracks",
        Some(&json!({ "inputName": input_name, "inputAudioTracks": Value::Object(tracks) })),
        3000,
    )
}

pub fn restore_discord_audio_tracks(settings: &Value, was_output_device: bool) -> ObsResult {
    if !was_output_device {
        let current = obs_request::invoke(
            "GetInputAudioTracks",
            Some(&json!({ "inputName": DISCORD_AUDIO_INPUT_NAME })),
            3000,
        );
        if current.code == 600 {
            return obs_ok();
        }
        if !current.ok {
            return current;
        }
        let Some(tracks) = current
            .data
            .as_ref()
            .and_then(|d| d.get("inputAudioTracks"))
            .and_then(Value::as_object)
        else {
            return obs_err(locales::message("settings.obsDidNotReturnDiscordAudio", &[]));
        };
        if tracks.len() != 6 {
            return obs_err(locales::message("settings.obsDidNotReturnDiscordAudio", &[]));
        }
        if tracks.values().any(|t| t.as_bool() == Some(true)) {
            return obs_ok();
        }
    }

    let set = set_audio_source_mixers_live(
        DISCORD_AUDIO_INPUT_NAME,
        audio_source_mixers(DISCORD_AUDIO_INPUT_NAME, settings),
    );
    if set.code == 600 { obs_ok() } else { set }
}

pub fn apply_audio_tracks_live(settings: &Value) -> Value {
    let mut applied: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for name in [DESKTOP_AUDIO_INPUT_NAME, DISCORD_AUDIO_INPUT_NAME, MIC_INPUT_NAME] {
        let mixers = audio_source_mixers(name, settings);
        if name == DISCORD_AUDIO_INPUT_NAME && mixers != 0 {
            let desktop = get_desktop_audio_capture_settings();
            if !desktop.ok && desktop.code != 600 {
                warnings.push(locales::message(
                    "settings.discordAudioTracksCouldNotBe",
                    &[("error", desktop.message)],
                ));
                continue;
            }
            if captures_output_device(desktop.data.as_ref().and_then(|d| d.get("inputSettings"))) {
                continue;
            }
        }
        let set = set_audio_source_mixers_live(name, mixers);
        if set.ok {
            if !applied.iter().any(|s| s == "audio tracks") {
                applied.push("audio tracks".into());
            }
        } else if set.unavailable {
            warnings.push(locales::message(
                "settings.theAudioTracksWereSavedBut",
                &[("error", set.message)],
            ));
            break;
        } else if set.code != 600 {
            warnings.push(locales::message(
                "settings.theAudioTracksWereSavedBut2",
                &[("name", name.to_string()), ("error", set.message)],
            ));
        }
    }
    let file = set_audio_tracks_in_scene_file(settings);
    if file.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = file
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        warnings.push(locales::message(
            "settings.theAudioTracksWereSavedBut3",
            &[("error", err)],
        ));
    }
    json!({ "applied": applied, "warnings": warnings })
}

pub fn set_audio_tracks_in_scene_file(settings: &Value) -> Value {
    let run = (|| -> Result<bool, String> {
        let path = scene_json::get_scene_collection_path()?;
        if !path.is_file() {
            return Ok(false);
        }
        let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let mut data: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
            .map_err(|e| e.to_string())?;
        let Some(sources) = data.get_mut("sources").and_then(Value::as_array_mut) else {
            return Ok(false);
        };
        let output_device = sources.iter().any(|src| {
            src.get("name").and_then(Value::as_str) == Some(DESKTOP_AUDIO_INPUT_NAME)
                && captures_output_device(src.get("settings"))
        });
        let mut changed = false;
        for src in sources.iter_mut() {
            let Some(sobj) = src.as_object_mut() else {
                continue;
            };
            let name = sobj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if name != DESKTOP_AUDIO_INPUT_NAME
                && name != DISCORD_AUDIO_INPUT_NAME
                && name != MIC_INPUT_NAME
            {
                continue;
            }
            let mixers = if name == DISCORD_AUDIO_INPUT_NAME && output_device {
                0
            } else {
                audio_source_mixers(&name, settings)
            };
            if sobj.get("mixers").and_then(Value::as_i64) == Some(mixers as i64) {
                continue;
            }
            sobj.insert("mixers".into(), json!(mixers));
            changed = true;
        }
        if changed {
            let pretty = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?;
            config::write_utf8(&path, &pretty).map_err(|e| e.to_string())?;
        }
        Ok(changed)
    })();
    match run {
        Ok(changed) => json!({ "ok": true, "changed": changed }),
        Err(msg) => json!({ "ok": false, "changed": false, "message": msg }),
    }
}

fn set_desktop_audio_capture_in_scene_file(settings: &Value) -> Value {
    let run = (|| -> Result<bool, String> {
        let path = scene_json::get_scene_collection_path()?;
        if !path.is_file() {
            return Ok(false);
        }
        let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let mut data: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
            .map_err(|e| e.to_string())?;
        let Some(sources) = data.get_mut("sources").and_then(Value::as_array_mut) else {
            return Ok(false);
        };
        let Some(desktop_pos) = sources
            .iter()
            .position(|s| s.get("name").and_then(Value::as_str) == Some(DESKTOP_AUDIO_INPUT_NAME))
        else {
            return Ok(false);
        };
        let output_device = schema::uses_output_device_recording(settings);
        if output_device
            && sources[desktop_pos].get("id").and_then(Value::as_str) != Some("audio_capture")
        {
            return Err(locales::message("settings.desktopAudioIsNotTheReplaykit", &[]));
        }
        let mut changed = false;
        let was_output_device;
        {
            let desktop = sources[desktop_pos].as_object_mut().unwrap();
            let mut input_settings = desktop
                .get("settings")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            was_output_device = captures_output_device(desktop.get("settings"));
            let before = Value::Object(input_settings.clone()).to_string();
            set_desktop_audio_capture_settings_object(&mut input_settings, settings);
            let after = Value::Object(input_settings.clone()).to_string();
            desktop.insert("settings".into(), Value::Object(input_settings));
            if before != after {
                changed = true;
            }
            if output_device
                && (desktop.get("monitoring_type").and_then(Value::as_i64) != Some(0)
                    || desktop.get("monitoring_enabled").and_then(Value::as_bool) == Some(true))
            {
                desktop.insert("monitoring_type".into(), json!(0));
                desktop.insert("monitoring_enabled".into(), Value::Bool(false));
                changed = true;
            }
        }
        if let Some(discord_src) = sources
            .iter_mut()
            .find(|s| s.get("name").and_then(Value::as_str) == Some(DISCORD_AUDIO_INPUT_NAME))
            .and_then(Value::as_object_mut)
            && (output_device
                || was_output_device
                || discord_src.get("mixers").and_then(Value::as_i64) == Some(0))
        {
            let mixers = audio_source_mixers(DISCORD_AUDIO_INPUT_NAME, settings);
            if discord_src.get("mixers").and_then(Value::as_i64) != Some(mixers as i64) {
                discord_src.insert("mixers".into(), json!(mixers));
                changed = true;
            }
        }
        if changed {
            let pretty = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?;
            config::write_utf8(&path, &pretty).map_err(|e| e.to_string())?;
        }
        Ok(changed)
    })();
    match run {
        Ok(changed) => json!({ "ok": true, "changed": changed }),
        Err(msg) => json!({ "ok": false, "changed": false, "message": msg }),
    }
}

pub fn mic_keys_changed(previous: &Value, settings: &Value) -> bool {
    MIC_SETTING_KEYS
        .iter()
        .any(|k| previous.get(*k) != settings.get(*k))
}

pub fn test_only_mic_changed(previous: &Value, settings: &Value) -> bool {
    let defaults = schema::get_default_settings();
    if let Some(obj) = defaults.as_object() {
        for key in obj.keys() {
            if MIC_SETTING_KEYS.contains(&key.as_str()) {
                continue;
            }
            if previous.get(key) != settings.get(key) {
                return false;
            }
        }
    }
    mic_keys_changed(previous, settings)
}

pub fn find_noise_suppress_filters(filters: &[Value]) -> Vec<Value> {
    filters
        .iter()
        .filter(|f| {
            f.get("filterKind")
                .and_then(Value::as_str)
                .is_some_and(|k| k.starts_with(crate::shared_values::OVERLAY_SCENE_MIC_NOISE_FILTER_KIND_PREFIX))
        })
        .cloned()
        .collect()
}

pub fn find_noise_gate_filters(filters: &[Value]) -> Vec<Value> {
    filters
        .iter()
        .filter(|f| f.get("filterKind").and_then(Value::as_str) == Some(NOISE_GATE_FILTER_KIND))
        .cloned()
        .collect()
}

pub fn gate_sensitivity(gates: &[Value]) -> i32 {
    let Some(active) = gates
        .iter()
        .find(|g| g.get("filterEnabled").and_then(Value::as_bool).unwrap_or(false))
    else {
        return audio::SENSITIVITY_MIN;
    };
    let open = active
        .get("filterSettings")
        .and_then(|s| s.get("open_threshold"))
        .and_then(Value::as_f64)
        .unwrap_or(NOISE_GATE_DEFAULT_OPEN_DB);
    (open.round() as i32).clamp(audio::SENSITIVITY_MIN, audio::SENSITIVITY_MAX)
}

pub fn read_mic_live() -> Option<Value> {
    let input = obs_request::invoke(
        "GetInputSettings",
        Some(&json!({ "inputName": MIC_INPUT_NAME })),
        3000,
    );
    if !input.ok {
        return None;
    }
    let filters = overlay_live::get_source_filter_list_live(MIC_INPUT_NAME);
    if filters.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let filter_array = filters.get("filters").and_then(Value::as_array)?;
    let noise_on = find_noise_suppress_filters(filter_array)
        .iter()
        .any(|f| f.get("filterEnabled").and_then(Value::as_bool).unwrap_or(false));
    let volume = gain_volume_from_filters(filter_array, MIC_GAIN_FILTER_NAME);
    let dev = input
        .data
        .as_ref()
        .and_then(|d| d.get("inputSettings"))
        .and_then(|s| s.get("device_id"))
        .and_then(Value::as_str);
    Some(json!({
        "micDeviceId": schema::normalize_mic_device_id(dev),
        "micVolume": volume.clamp(0, audio::VOLUME_MAX),
        "micNoiseSuppression": noise_on,
        "micInputSensitivity": gate_sensitivity(&find_noise_gate_filters(filter_array)),
    }))
}

pub fn sync_mic_from_obs(mut settings: Value) -> Value {
    let Some(live) = read_mic_live() else {
        return settings;
    };
    let mut changed = false;
    if let Some(obj) = settings.as_object_mut() {
        for &key in MIC_SETTING_KEYS {
            if obj.get(key) == live.get(key) {
                continue;
            }
            if let Some(val) = live.get(key) {
                obj.insert(key.to_string(), val.clone());
                changed = true;
            }
        }
    }
    if changed {
        schema::write_settings(&settings);
    }
    settings
}

pub fn apply_mic_live(settings: &mut Value, previous: &Value) -> Value {
    let mut applied: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let device_id = settings
        .get("micDeviceId")
        .and_then(Value::as_str)
        .unwrap_or(audio::DEFAULT_MIC_ID)
        .to_string();
    let volume = settings.get("micVolume").and_then(Value::as_i64).unwrap_or(100) as i32;
    let noise = settings
        .get("micNoiseSuppression")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sensitivity = settings
        .get("micInputSensitivity")
        .and_then(Value::as_i64)
        .unwrap_or(audio::SENSITIVITY_DEFAULT as i64) as i32;

    let Some(live) = read_mic_live() else {
        reconcile_mic_save(settings, previous, None, &mut warnings);
        return json!({ "applied": applied, "warnings": warnings });
    };

    if live.get("micDeviceId").and_then(Value::as_str).unwrap_or("") != device_id {
        let set = obs_request::invoke(
            "SetInputSettings",
            Some(&json!({
                "inputName": MIC_INPUT_NAME,
                "inputSettings": { "device_id": device_id },
                "overlay": true,
            })),
            3000,
        );
        if set.ok {
            applied.push("microphone device".into());
        } else {
            warnings.push(locales::message(
                "settings.couldNotSwitchTheMicrophoneError",
                &[("error", set.message)],
            ));
        }
    }
    if live.get("micVolume").and_then(Value::as_i64).unwrap_or(100) as i32 != volume || volume == 0 {
        let label = locales::message("settings.microphoneVolume3", &[]);
        apply_gain_volume_live(
            MIC_INPUT_NAME,
            MIC_GAIN_FILTER_NAME,
            &label,
            volume,
            &mut applied,
            &mut warnings,
        );
    }
    if live
        .get("micNoiseSuppression")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        != noise
    {
        apply_mic_noise_suppression_live(noise, &mut applied, &mut warnings);
    }
    if live
        .get("micInputSensitivity")
        .and_then(Value::as_i64)
        .unwrap_or(audio::SENSITIVITY_DEFAULT as i64) as i32
        != sensitivity
    {
        apply_mic_gate_live(sensitivity, &mut applied, &mut warnings);
    }

    if !warnings.is_empty() {
        let after = read_mic_live();
        reconcile_mic_save(settings, previous, after.as_ref(), &mut warnings);
    }
    json!({ "applied": applied, "warnings": warnings })
}

fn reconcile_mic_save(
    settings: &mut Value,
    previous: &Value,
    live: Option<&Value>,
    warnings: &mut Vec<String>,
) {
    let confirmed = live.unwrap_or(previous);
    if !mic_keys_changed(confirmed, settings) {
        return;
    }
    if let Some(obj) = settings.as_object_mut() {
        for &key in MIC_SETTING_KEYS {
            if let Some(v) = confirmed.get(key) {
                obj.insert(key.to_string(), v.clone());
            }
        }
    }
    schema::write_settings(settings);
    warnings.push(locales::message("settings.micSettingsReverted", &[]));
}

pub fn apply_mic_noise_suppression_live(
    enabled: bool,
    applied: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let list = overlay_live::get_source_filter_list_live(MIC_INPUT_NAME);
    if list.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = list
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        warnings.push(locales::message(
            "settings.couldNotReadTheMicrophoneFilters",
            &[("error", err)],
        ));
        return;
    }
    let filters = list
        .get("filters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let existing = find_noise_suppress_filters(&filters);

    if existing.is_empty() {
        if !enabled {
            return;
        }
        let create = obs_request::invoke(
            "CreateSourceFilter",
            Some(&json!({
                "sourceName": MIC_INPUT_NAME,
                "filterName": MIC_NOISE_FILTER_NAME,
                "filterKind": NOISE_SUPPRESS_FILTER_KIND,
                "filterSettings": { "method": "rnnoise" },
            })),
            3000,
        );
        if !create.ok {
            warnings.push(locales::message(
                "settings.couldNotAddNoiseSuppressionError",
                &[("error", create.message)],
            ));
            return;
        }
        let mv = obs_request::invoke(
            "SetSourceFilterIndex",
            Some(&json!({
                "sourceName": MIC_INPUT_NAME,
                "filterName": MIC_NOISE_FILTER_NAME,
                "filterIndex": 0,
            })),
            3000,
        );
        if !mv.ok {
            warnings.push(locales::message(
                "settings.noiseSuppressionWasAddedButCould",
                &[("error", mv.message)],
            ));
        }
        applied.push("microphone noise suppression on".into());
        return;
    }

    let targets: Vec<&Value> = if enabled {
        existing.iter().take(1).collect()
    } else {
        existing
            .iter()
            .filter(|f| f.get("filterEnabled").and_then(Value::as_bool).unwrap_or(false))
            .collect()
    };
    for filter in targets {
        let fname = filter.get("filterName").and_then(Value::as_str).unwrap_or("");
        let toggle = obs_request::invoke(
            "SetSourceFilterEnabled",
            Some(&json!({
                "sourceName": MIC_INPUT_NAME,
                "filterName": fname,
                "filterEnabled": enabled,
            })),
            3000,
        );
        if toggle.ok {
            applied.push(if enabled {
                "microphone noise suppression on".into()
            } else {
                "microphone noise suppression off".into()
            });
        } else {
            warnings.push(locales::message(
                "settings.couldNotChangeNoiseSuppressionError",
                &[("error", toggle.message)],
            ));
        }
    }
}

pub fn apply_mic_gate_live(
    sensitivity: i32,
    applied: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let list = overlay_live::get_source_filter_list_live(MIC_INPUT_NAME);
    if list.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = list
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        warnings.push(locales::message(
            "settings.couldNotReadTheMicrophoneFilters",
            &[("error", err)],
        ));
        return;
    }
    let filters = list
        .get("filters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let gates = find_noise_gate_filters(&filters);

    if sensitivity <= audio::SENSITIVITY_MIN {
        for gate in gates
            .iter()
            .filter(|g| g.get("filterEnabled").and_then(Value::as_bool).unwrap_or(false))
        {
            let fname = gate.get("filterName").and_then(Value::as_str).unwrap_or("");
            let off = obs_request::invoke(
                "SetSourceFilterEnabled",
                Some(&json!({
                    "sourceName": MIC_INPUT_NAME,
                    "filterName": fname,
                    "filterEnabled": false,
                })),
                3000,
            );
            if off.ok {
                applied.push("microphone input sensitivity off".into());
            } else {
                warnings.push(locales::message(
                    "settings.couldNotTurnTheNoiseGate",
                    &[("error", off.message)],
                ));
            }
        }
        return;
    }

    let existing = gates
        .iter()
        .find(|g| g.get("filterEnabled").and_then(Value::as_bool).unwrap_or(false))
        .or_else(|| gates.first());
    let mut gap = GATE_HYSTERESIS_DB;
    if let Some(ex) = existing {
        let old_open = ex
            .get("filterSettings")
            .and_then(|s| s.get("open_threshold"))
            .and_then(Value::as_f64)
            .unwrap_or(NOISE_GATE_DEFAULT_OPEN_DB);
        let old_close = ex
            .get("filterSettings")
            .and_then(|s| s.get("close_threshold"))
            .and_then(Value::as_f64)
            .unwrap_or(NOISE_GATE_DEFAULT_CLOSE_DB);
        if old_open > old_close {
            gap = old_open - old_close;
        }
    }
    let thresholds = json!({
        "open_threshold": sensitivity as f64,
        "close_threshold": (sensitivity as f64 - gap).max(audio::SENSITIVITY_MIN as f64),
    });

    let Some(ex) = existing else {
        let create = obs_request::invoke(
            "CreateSourceFilter",
            Some(&json!({
                "sourceName": MIC_INPUT_NAME,
                "filterName": MIC_GATE_FILTER_NAME,
                "filterKind": NOISE_GATE_FILTER_KIND,
                "filterSettings": thresholds,
            })),
            3000,
        );
        if create.ok {
            applied.push("microphone input sensitivity".into());
        } else {
            warnings.push(locales::message(
                "settings.couldNotAddTheNoiseGate",
                &[("error", create.message)],
            ));
        }
        return;
    };

    let name = ex.get("filterName").and_then(Value::as_str).unwrap_or("");
    let set = obs_request::invoke(
        "SetSourceFilterSettings",
        Some(&json!({
            "sourceName": MIC_INPUT_NAME,
            "filterName": name,
            "filterSettings": thresholds,
            "overlay": true,
        })),
        3000,
    );
    if !set.ok {
        warnings.push(locales::message(
            "settings.couldNotSetTheInputSensitivity",
            &[("error", set.message)],
        ));
        return;
    }
    if !ex.get("filterEnabled").and_then(Value::as_bool).unwrap_or(false) {
        let on = obs_request::invoke(
            "SetSourceFilterEnabled",
            Some(&json!({
                "sourceName": MIC_INPUT_NAME,
                "filterName": name,
                "filterEnabled": true,
            })),
            3000,
        );
        if !on.ok {
            warnings.push(locales::message(
                "settings.theInputSensitivityWasSetBut",
                &[("error", on.message)],
            ));
            return;
        }
    }
    applied.push("microphone input sensitivity".into());
}

pub fn apply_audio_volumes_live(settings: &Value) -> Value {
    let mut applied: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let desktop_vol = settings
        .get("desktopAudioVolume")
        .and_then(Value::as_i64)
        .unwrap_or(100) as i32;
    let discord_vol = settings
        .get("discordAudioVolume")
        .and_then(Value::as_i64)
        .unwrap_or(100) as i32;
    apply_gain_volume_live(
        DESKTOP_AUDIO_INPUT_NAME,
        DESKTOP_GAIN_FILTER_NAME,
        &locales::message("settings.desktopAudioVolume", &[]),
        desktop_vol,
        &mut applied,
        &mut warnings,
    );
    apply_gain_volume_live(
        DISCORD_AUDIO_INPUT_NAME,
        DISCORD_GAIN_FILTER_NAME,
        &locales::message("settings.discordAudioVolume2", &[]),
        discord_vol,
        &mut applied,
        &mut warnings,
    );
    json!({ "applied": applied, "warnings": warnings })
}

pub fn sync_audio_volumes_from_obs(mut settings: Value) -> Value {
    let mut changed = false;
    if let Some(desktop) = read_gain_volume_live(DESKTOP_AUDIO_INPUT_NAME, DESKTOP_GAIN_FILTER_NAME)
        && settings.get("desktopAudioVolume").and_then(Value::as_i64) != Some(desktop as i64)
    {
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("desktopAudioVolume".into(), json!(desktop));
        }
        changed = true;
    }
    if let Some(discord) = read_gain_volume_live(DISCORD_AUDIO_INPUT_NAME, DISCORD_GAIN_FILTER_NAME)
        && settings.get("discordAudioVolume").and_then(Value::as_i64) != Some(discord as i64)
    {
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("discordAudioVolume".into(), json!(discord));
        }
        changed = true;
    }
    if changed {
        schema::write_settings(&settings);
    }
    settings
}

pub fn ensure_desktop_audio_exclusions() {
    store::with_gate(|| {
        let current = get_desktop_audio_capture_settings();
        if !current.ok {
            return;
        }
        let settings = schema::read_settings();
        let input_settings = current.data.as_ref().and_then(|d| d.get("inputSettings"));
        if schema::uses_output_device_recording(&settings) || captures_output_device(input_settings) {
            return;
        }
        if input_settings
            .and_then(|s| s.get("exclude"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            return;
        }
        let excluded: Vec<String> = input_settings
            .and_then(|s| s.get("executable_list"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|e| {
                e.get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        let all_present = desktop_audio_exclude_list().iter().all(|name| {
            excluded
                .iter()
                .any(|ex| ex.eq_ignore_ascii_case(name))
        });
        if all_present {
            return;
        }
        let result = set_desktop_audio_capture_settings_live(&settings, current);
        if !result.ok {
            log::write(&format!("EnsureDesktopAudioExclusions: {}", result.message));
        }
    });
}

#[derive(Clone, Copy)]
pub struct ApplyLiveOptions<'a> {
    pub restart_obs: bool,
    pub apply_overlay: bool,
    pub recreate_bongo: bool,
    pub apply_motion_blur: bool,
    pub apply_runtime_outputs: bool,
    pub apply_video_settings: bool,
    pub apply_replay_buffer_output: bool,
    pub previous_mic: Option<&'a Value>,
    pub apply_audio_volumes: bool,
    pub rebuild_input_overlay: bool,
    pub apply_sleep: bool,
    pub apply_screenshare_capture: bool,
}

impl Default for ApplyLiveOptions<'_> {
    fn default() -> Self {
        Self {
            restart_obs: false,
            apply_overlay: true,
            recreate_bongo: true,
            apply_motion_blur: true,
            apply_runtime_outputs: true,
            apply_video_settings: true,
            apply_replay_buffer_output: true,
            previous_mic: None,
            apply_audio_volumes: false,
            rebuild_input_overlay: false,
            apply_sleep: false,
            apply_screenshare_capture: true,
        }
    }
}

// master orchestrator: brings running OBS and its on-disk profile/ini config in line with saved settings; screenshare capture and discord output apply on every call rather than behind apply_overlay/restart_obs, with no prepare-for-restart file edit branch for either, except that a save which only moves or restyles the overlay skips the capture apply, since setting the captures again restarts them and the restart shows as black frames in the recording and the stream
pub fn apply_live_settings(settings: &mut Value, opts: ApplyLiveOptions<'_>) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    let mut applied: Vec<String> = Vec::new();
    let preset_name = settings
        .get("recordingPreset")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let preset = recording::get_preset_spec(&preset_name, settings);
    let encoder = recording::get_encoder_spec(settings, &preset);
    if let Some(w) = encoder.get("warning").and_then(Value::as_str)
        && !w.is_empty()
    {
        warnings.push(w.to_string());
    }
    if settings
        .get("motionBlurEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && !test_shaderfilter_plugin_installed()
    {
        warnings.push(locales::message("settings.motionBlurWasSavedButObs", &[]));
    }

    let clip_dir = settings
        .get("clipDir")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let clip_dir_res = (|| -> Result<(), String> {
        if !clip_dir.is_empty() {
            fs::create_dir_all(&clip_dir).map_err(|e| e.to_string())?;
        }
        obs_config::update_helper_config_clip_dir(&clip_dir)
    })();
    match clip_dir_res {
        Ok(()) => applied.push("clip folder".into()),
        Err(err) => warnings.push(locales::message(
            "settings.clipFolderWasSavedButThe",
            &[("error", err)],
        )),
    }

    let startup = obs_config::set_obs_startup_setting(
        settings
            .get("obsStartupEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    );
    if startup.get("ok").and_then(Value::as_bool) == Some(true) {
        applied.push("Windows startup".into());
    } else {
        let err = startup
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        warnings.push(locales::message(
            "settings.windowsStartupWasSavedButWindows",
            &[("error", err)],
        ));
    }

    let close_warning = obs_config::set_obs_close_warning_config(
        settings
            .get("disableObsCloseWarning")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    );
    if close_warning.get("ok").and_then(Value::as_bool) == Some(true) {
        applied.push("OBS close warning".into());
    } else {
        let err = close_warning
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        warnings.push(locales::message(
            "settings.obsCloseWarningWasSavedBut",
            &[("error", err)],
        ));
    }

    if opts.apply_sleep {
        let sleep_override = obs_config::apply_sleep_override_setting(
            settings
                .get("allowSleepWhileActive")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
        extend_strings(&mut applied, sleep_override.get("applied"));
        extend_strings(&mut warnings, sleep_override.get("warnings"));
    }

    let mut profile_updates: Vec<(String, String, String)> = Vec::new();
    if let Some(arr) = preset.get("profile").and_then(Value::as_array) {
        for u in arr {
            if let Some(row) = u.as_array()
                && row.len() >= 3
            {
                profile_updates.push((
                    row[0].as_str().unwrap_or("").to_string(),
                    row[1].as_str().unwrap_or("").to_string(),
                    row[2].as_str().unwrap_or("").to_string(),
                ));
            }
        }
    }
    let replay_seconds = settings
        .get("replaySeconds")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let rb_size_mb = schema::scaled_rb_size_mb(&preset_name, replay_seconds, &preset) as i64;
    let enc_id = encoder
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    profile_updates.push(("AdvOut".into(), "RecRB".into(), "true".into()));
    profile_updates.push(("AdvOut".into(), "RecRBTime".into(), replay_seconds.to_string()));
    profile_updates.push(("AdvOut".into(), "RecRBSize".into(), rb_size_mb.to_string()));
    profile_updates.push(("AdvOut".into(), "RecEncoder".into(), enc_id));
    profile_updates.push((
        "AdvOut".into(),
        "RecTracks".into(),
        rec_tracks_value(settings).to_string(),
    ));
    profile_updates.push((
        "Hotkeys".into(),
        "ReplayBuffer".into(),
        obs_config::convert_clip_keybind_to_basic_ini(
            settings.get("clipKeybind"),
            settings.get("clipKeybindExtra"),
        ),
    ));
    profile_updates.push((
        "Hotkeys".into(),
        "OBSBasic.SaveReplayBuffer".into(),
        obs_config::convert_recording_keybind_to_basic_ini(
            settings.get("clipKeybind"),
            settings.get("clipKeybindExtra"),
        ),
    ));
    let recording_hotkey = obs_config::convert_recording_keybind_to_basic_ini(
        settings.get("recordingKeybind"),
        settings.get("recordingKeybindExtra"),
    );
    profile_updates.push((
        "Hotkeys".into(),
        "OBSBasic.StartRecording".into(),
        recording_hotkey,
    ));
    profile_updates.push((
        "Hotkeys".into(),
        "OBSBasic.StopRecording".into(),
        hotkeys::recording_stop_hotkey(settings),
    ));
    profile_updates.push((
        "Hotkeys".into(),
        "OBSBasic.Screenshot".into(),
        obs_config::convert_recording_keybind_to_basic_ini(
            settings.get("screenshotKeybind"),
            settings.get("screenshotKeybindExtra"),
        ),
    ));

    let resolved_clip_dir = if clip_dir.trim().is_empty() {
        config::get_default_clip_dir().to_string_lossy().to_string()
    } else {
        clip_dir.clone()
    };
    if let Err(e) = fs::create_dir_all(&resolved_clip_dir) {
        log::write(&format!("resolvedClipDir mkdir: {e}"));
    }
    profile_updates.push((
        "SimpleOutput".into(),
        "FilePath".into(),
        resolved_clip_dir.clone(),
    ));
    profile_updates.push((
        "AdvOut".into(),
        "RecFilePath".into(),
        resolved_clip_dir.clone(),
    ));
    profile_updates.push(("AdvOut".into(), "FFFilePath".into(), resolved_clip_dir));

    let encoder_write = recording::write_record_encoder_json(&encoder);
    if encoder_write.get("ok").and_then(Value::as_bool) == Some(true) {
        applied.push("recording encoder settings".into());
    } else {
        let err = encoder_write
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        warnings.push(locales::message(
            "settings.recordingCodecWasSavedButEncoder",
            &[("error", err)],
        ));
    }

    for (section, key, value) in &profile_updates {
        let r = obs_config::set_obs_profile_parameter_safe(section, key, value);
        if !r.ok {
            warnings.push(locales::message(
                "settings.obsDidNotAcceptSectionKey",
                &[
                    ("section", section.clone()),
                    ("key", key.clone()),
                    ("error", r.message),
                ],
            ));
        }
    }

    applied.push("OBS profile settings".into());
    applied.push("OBS recording folder".into());

    let audio_tracks = apply_audio_tracks_live(settings);
    extend_strings(&mut applied, audio_tracks.get("applied"));
    extend_strings(&mut warnings, audio_tracks.get("warnings"));

    if opts.apply_runtime_outputs {
        let outputs = apply_runtime_outputs_live(
            settings,
            &preset,
            opts.restart_obs,
            opts.apply_video_settings,
            opts.apply_replay_buffer_output,
        );
        extend_strings(&mut applied, outputs.get("applied"));
        extend_strings(&mut warnings, outputs.get("warnings"));
    }

    if opts.apply_screenshare_capture {
        let screenshare_capture = overlay_live::apply_screenshare_capture_live(settings, Some(&preset));
        extend_strings(&mut applied, screenshare_capture.get("applied"));
        extend_strings(&mut warnings, screenshare_capture.get("warnings"));
    }

    let discord_output = apply_discord_output_live(settings);
    extend_strings(&mut applied, discord_output.get("applied"));
    extend_strings(&mut warnings, discord_output.get("warnings"));

    if opts.apply_overlay || opts.apply_motion_blur {
        if opts.restart_obs {
            let overlay_file = overlay_live::set_overlay_scene_file(settings, &preset);
            if overlay_file.get("ok").and_then(Value::as_bool) == Some(true) {
                applied.push("OBS overlay scene file".into());
            } else {
                let err = overlay_file
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                warnings.push(locales::message(
                    "settings.overlaySettingWasSavedButThe",
                    &[("error", err)],
                ));
            }
        } else {
            if opts.apply_overlay {
                let overlay = recording::apply_overlay_live(
                    settings,
                    &preset,
                    opts.recreate_bongo,
                    opts.rebuild_input_overlay,
                );
                if overlay.get("ok").and_then(Value::as_bool) == Some(true) {
                    applied.push("OBS overlay".into());
                } else {
                    extend_strings(&mut warnings, overlay.get("warnings"));
                }
            }
            if opts.apply_motion_blur {
                let motion_blur = apply_motion_blur_live(settings);
                extend_strings(&mut applied, motion_blur.get("applied"));
                extend_strings(&mut warnings, motion_blur.get("warnings"));
            }
        }
    }

    if let Some(prev_mic) = opts.previous_mic {
        let mic = apply_mic_live(settings, prev_mic);
        extend_strings(&mut applied, mic.get("applied"));
        extend_strings(&mut warnings, mic.get("warnings"));
    }

    if opts.apply_audio_volumes {
        let vol = apply_audio_volumes_live(settings);
        extend_strings(&mut applied, vol.get("applied"));
        extend_strings(&mut warnings, vol.get("warnings"));
    }

    let restart_reason = if opts.restart_obs {
        "Recording quality, GPU-use, clip-size, codec, audio tracks, theme, font, or interface layout changes require OBS to restart."
    } else {
        ""
    };

    json!({
        "applied": applied,
        "warnings": warnings,
        "restartRequired": opts.restart_obs,
        "restartReason": restart_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_mixers_and_rec_tracks_match_spec() {
        let sep = json!({ "recordingSeparateAudioTracks": true, "recordingAudioMode": "all" });
        assert_eq!(rec_tracks_value(&sep), "15");
        assert_eq!(audio_source_mixers(DESKTOP_AUDIO_INPUT_NAME, &sep), 1 | 2);
        assert_eq!(audio_source_mixers(DISCORD_AUDIO_INPUT_NAME, &sep), 1 | 4);
        assert_eq!(audio_source_mixers(MIC_INPUT_NAME, &sep), 1 | 8);

        let merged = json!({ "recordingSeparateAudioTracks": false, "recordingAudioMode": "all" });
        assert_eq!(rec_tracks_value(&merged), "1");
        assert_eq!(audio_source_mixers(DESKTOP_AUDIO_INPUT_NAME, &merged), 63);
        assert_eq!(audio_source_mixers(DISCORD_AUDIO_INPUT_NAME, &merged), 63);

        let dev = json!({ "recordingSeparateAudioTracks": true, "recordingAudioMode": "output_device" });
        assert_eq!(audio_source_mixers(DISCORD_AUDIO_INPUT_NAME, &dev), 0);
    }

    #[test]
    fn gain_gate_and_motion_blur_filter_lookup() {
        let filters = vec![
            json!({
                "filterName": MIC_GAIN_FILTER_NAME,
                "filterKind": GAIN_FILTER_KIND,
                "filterSettings": { "db": 0.0 },
            }),
            json!({
                "filterName": MIC_GATE_FILTER_NAME,
                "filterKind": NOISE_GATE_FILTER_KIND,
                "filterEnabled": true,
                "filterSettings": { "open_threshold": -34.6 },
            }),
            json!({
                "filterName": "Custom Blur",
                "filterKind": OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
                "filterSettings": { "shader_file_name": "C:/obs/examples/motion_blur.shader" },
            }),
            json!({
                "filterName": "Old Composite",
                "filterKind": OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND,
            }),
        ];
        assert_eq!(gain_volume_from_filters(&filters, MIC_GAIN_FILTER_NAME), 100);
        assert_eq!(gain_volume_from_filters(&filters, DESKTOP_GAIN_FILTER_NAME), 100);
        assert_eq!(gate_sensitivity(&find_noise_gate_filters(&filters)), -35);
        assert_eq!(get_motion_blur_live_filter_name(&filters), "Custom Blur");
        assert_eq!(
            get_retired_motion_blur_live_filter_names(&filters),
            vec!["Old Composite"]
        );
    }

    #[test]
    fn same_program_list_is_case_insensitive_set() {
        let a = json!([{ "value": "Discord.exe" }, { "value": "obs64.exe" }]);
        let b = json!([{ "value": "OBS64.EXE" }, { "value": "discord.exe" }]);
        let c = json!([{ "value": "discord.exe" }]);
        assert!(same_program_list(Some(&a), Some(&b)));
        assert!(!same_program_list(Some(&a), Some(&c)));
    }
}
