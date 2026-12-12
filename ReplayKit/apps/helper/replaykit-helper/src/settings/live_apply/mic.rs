// runtime outputs, desktop audio mixer, Discord output, motion blur, mic/audio gain filters,
// and the master live-apply orchestrator
use crate::audio;
use crate::locales;
use crate::obs_request::{self};
use crate::settings::{overlay_live, schema};
use crate::shared::audio_volume;
use crate::shared_values::{
    OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME,
    OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME, OVERLAY_SCENE_MIC_NOISE_FILTER_NAME,
    OVERLAY_SCENE_MIC_SOURCE_NAME,
};
use serde_json::{Value, json};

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
        let _ = schema::write_settings(&settings);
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

pub(super) fn reconcile_mic_save(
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
    let _ = schema::write_settings(settings);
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

