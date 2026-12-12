// runtime outputs, desktop audio mixer, Discord output, motion blur, mic/audio gain filters,
// and the master live-apply orchestrator
use crate::config;
use crate::locales;
use crate::log;
use crate::obs_request::{self, ObsResult};
use crate::settings::{overlay_live, scene_json, schema, store};
use crate::shared::audio_volume;
use crate::shared_values::{
    OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME,
    OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME, OVERLAY_SCENE_MIC_NOISE_FILTER_NAME,
    OVERLAY_SCENE_MIC_SOURCE_NAME,
};
use serde_json::{Map, Value, json};
use std::fs;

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

pub(super) fn set_audio_source_mixers_live(input_name: &str, mixers: i32) -> ObsResult {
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

pub(super) fn set_desktop_audio_capture_in_scene_file(settings: &Value) -> Value {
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
        let _ = schema::write_settings(&settings);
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

