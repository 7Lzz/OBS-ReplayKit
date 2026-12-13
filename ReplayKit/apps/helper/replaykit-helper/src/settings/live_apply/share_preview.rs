// runtime outputs, desktop audio mixer, Discord output, motion blur, mic/audio gain filters,
// and the master live-apply orchestrator
use crate::audio;
use crate::config;
use crate::discord;
use crate::locales;
use crate::obs_request::{self, ObsResult};
use crate::settings::{bridge, obs_config, scene_json, schema, store};
use crate::shared::audio_volume;
use crate::shared_values::{
    OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME,
    OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME, OVERLAY_SCENE_MIC_NOISE_FILTER_NAME,
    OVERLAY_SCENE_MIC_SOURCE_NAME,
};
use serde_json::{Map, Value, json};
use std::fs;
use std::thread;
use std::time::Duration;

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

use super::*;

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

pub(super) fn set_desktop_audio_capture_settings_object(settings_obj: &mut Map<String, Value>, settings: &Value) {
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

pub(super) fn obs_err(msg: String) -> ObsResult {
    ObsResult {
        ok: false,
        unavailable: false,
        request_type: String::new(),
        code: 0,
        message: msg,
        data: None,
    }
}

pub(super) fn obs_ok() -> ObsResult {
    ObsResult {
        ok: true,
        unavailable: false,
        request_type: String::new(),
        code: 0,
        message: String::new(),
        data: None,
    }
}

pub(super) fn set_desktop_audio_capture_settings_live(settings: &Value, current: ObsResult) -> ObsResult {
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
    store::with_save_apply_lock(|| {
        let (settings, available, blocked) = store::with_gate(|| {
            let mut settings = schema::read_settings();
            if let Some(obj) = settings.as_object_mut() {
                obj.insert("discord_output_mode".into(), json!("projector"));
                obj.insert("shareMode".into(), json!("projector"));
            }
            let available = schema::test_discord_screenshare_enabled(&settings);
            if enabled && !available {
                if let Some(obj) = settings.as_object_mut() {
                    obj.insert("discord_projector_enabled".into(), Value::Bool(false));
                }
                settings = schema::normalize(&settings);
                let _ = schema::write_settings(&settings);
                return (settings, false, true);
            }
            if let Some(obj) = settings.as_object_mut() {
                obj.insert("discord_projector_enabled".into(), Value::Bool(enabled));
            }
            settings = schema::normalize(&settings);
            let _ = schema::write_settings(&settings);
            (settings, available, false)
        });
        if blocked {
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
        let live_result = apply_discord_output_live(&settings);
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
