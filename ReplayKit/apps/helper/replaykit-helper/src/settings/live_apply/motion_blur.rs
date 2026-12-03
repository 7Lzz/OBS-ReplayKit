// runtime outputs, desktop audio mixer, Discord output, motion blur, mic/audio gain filters,
// and the master live-apply orchestrator
use crate::locales;
use crate::obs_request::{self};
use crate::settings::scene_json;
use crate::shared::audio_volume;
use crate::shared_values::{
    OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME,
    OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME, OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
    OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME, OVERLAY_SCENE_MIC_NOISE_FILTER_NAME,
    OVERLAY_SCENE_MIC_SOURCE_NAME, OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
    OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME, OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND,
    OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
};
use serde_json::{Value, json};
use std::path::Path;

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
