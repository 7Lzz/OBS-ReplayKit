use self::audio_tracks::*;
use self::mic::*;
use self::motion_blur::*;
use self::share_preview::*;
pub mod audio_tracks;
pub mod mic;
pub mod motion_blur;
pub mod share_preview;

pub use audio_tracks::*;
pub use mic::*;
pub use motion_blur::*;
pub use share_preview::*;

// runtime outputs, desktop audio mixer, Discord output, motion blur, mic/audio gain filters,
// and the master live-apply orchestrator
use crate::config;
use crate::locales;
use crate::log;
use crate::obs_request::{self};
use crate::settings::{bridge, hotkeys, obs_config, overlay_live, recording, schema};
use crate::shared::audio_volume;
use crate::shared_values::{
    DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS, OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME,
    OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME, OVERLAY_SCENE_MIC_NOISE_FILTER_NAME,
    OVERLAY_SCENE_MIC_SOURCE_NAME,
};
use crate::state::state;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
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
        use crate::shared_values::{
            OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND, OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND,
        };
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
