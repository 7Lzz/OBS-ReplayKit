// defaults a build turns on for installs that already exist. every step runs once per install: the id of a finished step goes into defaults_applied.json and from then on whatever the user sets stays as it is. runs at the end of a setup or an update with obs closed, since it edits the files of obs itself
use crate::config;
use crate::error::SetupError;
use crate::installer;
use crate::prefs;
use crate::setup_locale;
use crate::transform;
use crate::version_info;
use crate::websocket_config;
use chrono::Utc;
use replaykit_shared::obs_ini;
use replaykit_shared::state_layout;
use replaykit_shared::values::{
    DEFAULT_OPEN_CLIPS_KEY, DEFAULT_OPEN_CLIPS_MODIFIER, OVERLAY_SCENE_MIC_NOISE_FILTER_KIND_PREFIX,
    OVERLAY_SCENE_MIC_NOISE_FILTER_NAME, OVERLAY_SCENE_MIC_SOURCE_NAME,
    STATE_LAYOUT_DEFAULTS_APPLIED_FILE,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const TOOLBARS_STEP: &str = "toolbars-off-v1";
const TRACKS_STEP: &str = "separate-audio-tracks-v1";
const NOISE_STEP: &str = "mic-noise-suppression-v1";
const OPEN_CLIPS_KEY_STEP: &str = "open-clips-alt-z-v1";
const WEBSOCKET_OFF_STEP: &str = "obs-websocket-server-off-v1";

pub fn marker_path() -> PathBuf {
    state_layout::resolve(config::replaykit_config(), STATE_LAYOUT_DEFAULTS_APPLIED_FILE)
}

fn scene_path() -> PathBuf {
    config::obs_config()
        .join("basic")
        .join("scenes")
        .join("Untitled.json")
}

fn basic_ini_path() -> PathBuf {
    config::obs_config()
        .join("basic")
        .join("profiles")
        .join("Untitled")
        .join("basic.ini")
}

fn user_ini_path() -> PathBuf {
    config::obs_config().join("user.ini")
}

pub fn run(log: &mut dyn FnMut(&str)) -> bool {
    let Some(mut done) = read_done(log) else {
        // fail closed: a marker that cannot be read could mean the defaults already ran, and running them again would put them over a choice the user made
        return false;
    };
    let mut complete = true;

    type StepFn = fn(&mut dyn FnMut(&str)) -> Result<bool, SetupError>;
    let steps: &[(&str, &str, StepFn)] = &[
        (TOOLBARS_STEP, "source toolbar and status bar off", |_| hide_toolbars_and_status_bar()),
        (TRACKS_STEP, "separate audio tracks on", |_| enable_separate_audio_tracks()),
        (NOISE_STEP, "mic noise suppression on", |_| enable_mic_noise_suppression()),
        (OPEN_CLIPS_KEY_STEP, "open clips hotkey alt + z", |_| set_open_clips_hotkey()),
        (WEBSOCKET_OFF_STEP, "obs-websocket server off", |l| websocket_config::turn_server_off(Some(l))),
    ];

    for &(id, what, apply) in steps {
        if done.contains(id) {
            continue;
        }
        // best effort on purpose: whatever goes wrong inside a step (a locked file, a scene that does not parse, a missing bundle) must never fail the install or the update around it
        match apply(log) {
            Ok(true) => {
                done.insert(id.to_string());
                if let Err(e) = write_done(&done) {
                    complete = false;
                    log(&format!("warn: default not applied ({what}): {}", e.english()));
                    continue;
                }
                log(&format!("default applied: {what}"));
            }
            Ok(false) => {
                log(&format!(
                    "warn: default not applied ({what}), it is tried again on the next update"
                ));
                complete = false;
            }
            Err(e) => {
                complete = false;
                log(&format!("warn: default not applied ({what}): {}", e.english()));
            }
        }
    }
    complete
}

fn read_done(log: &mut dyn FnMut(&str)) -> Option<BTreeSet<String>> {
    let mut done = BTreeSet::new();
    let path = marker_path();
    if !path.is_file() {
        return Some(done);
    }
    let res: Result<(), SetupError> = (|| {
        let raw = fs::read_to_string(&path)?;
        let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
        let marker: Value = serde_json::from_str(clean)?;
        let Some(steps) = marker.get("steps").and_then(Value::as_array) else {
            return Err(SetupError::plain(setup_locale::message(
                "setup.theDefaultsMarkerHasNoValid",
                &[],
            )));
        };
        for id in steps {
            let Some(value) = id.as_str() else {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.theDefaultsMarkerContainsAnInvalid",
                    &[],
                )));
            };
            if value.is_empty() {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.theDefaultsMarkerContainsAnInvalid",
                    &[],
                )));
            }
            done.insert(value.to_string());
        }
        Ok(())
    })();
    match res {
        Ok(()) => Some(done),
        Err(e) => {
            log(&format!(
                "warn: default settings were not applied, {} cannot be read: {}",
                path.display(),
                e.english()
            ));
            None
        }
    }
}

fn write_done(done: &BTreeSet<String>) -> Result<(), SetupError> {
    let marker = json!({
        "steps": done.iter().collect::<Vec<_>>(),
        "version": version_info::version(),
        "updatedAt": Utc::now().to_rfc3339(),
    });
    let path = marker_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_text(&path, &format!("{}\n", serde_json::to_string_pretty(&marker)?))
}

fn write_text(path: &Path, text: &str) -> Result<(), SetupError> {
    installer::write_with_retry(|| replaykit_shared::win32_common::write_file_atomic(path, text.as_bytes()))?;
    Ok(())
}

// the view menu toggles of obs; a machine without a user.ini yet reads the bundled seed, which has both off
fn hide_toolbars_and_status_bar() -> Result<bool, SetupError> {
    let path = user_ini_path();
    if !path.is_file() {
        return Ok(true);
    }
    let text = config::read_text_file_flexible(&path)?;
    let next = obs_ini::set(&text, "BasicWindow", "ShowListboxToolbars", "false");
    let next = obs_ini::set(&next, "BasicWindow", "ShowStatusBar", "false");
    if text != next {
        write_text(&path, &next)?;
    }
    Ok(true)
}

// only an absent hotkey gets the default; an empty object is an explicitly cleared binding
fn set_open_clips_hotkey() -> Result<bool, SetupError> {
    let path = prefs::runtime_settings_file();
    if !path.is_file() {
        return Ok(true);
    }
    let raw = fs::read_to_string(&path)?;
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let mut settings: Value = serde_json::from_str(clean)?;
    let Some(obj) = settings.as_object_mut() else {
        return Ok(true);
    };
    if obj.contains_key("openClipsKeybind") {
        return Ok(true);
    }
    let mut kb = Map::new();
    kb.insert(DEFAULT_OPEN_CLIPS_MODIFIER.into(), json!(true));
    kb.insert("key".into(), json!(DEFAULT_OPEN_CLIPS_KEY));
    obj.insert("openClipsKeybind".into(), Value::Object(kb));
    write_text(&path, &format!("{}\n", serde_json::to_string_pretty(&settings)?))?;
    Ok(true)
}

// the setting the helper reads, the track mask of the replaykit profile, and the track bits of the three recording audio sources in the scene
fn enable_separate_audio_tracks() -> Result<bool, SetupError> {
    let settings_path = prefs::runtime_settings_file();
    if settings_path.is_file() {
        let raw = fs::read_to_string(&settings_path)?;
        let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
        let mut settings: Value = serde_json::from_str(clean)?;
        if let Some(obj) = settings.as_object_mut()
            && obj.get("recordingSeparateAudioTracks").and_then(Value::as_bool) != Some(true)
        {
            obj.insert("recordingSeparateAudioTracks".into(), json!(true));
            write_text(
                &settings_path,
                &format!("{}\n", serde_json::to_string_pretty(&settings)?),
            )?;
        }
    }
    let ini_path = basic_ini_path();
    if ini_path.is_file() {
        let text = config::read_text_file_flexible(&ini_path)?;
        let next = obs_ini::set(&text, "AdvOut", "RecTracks", "15");
        if text != next {
            write_text(&ini_path, &next)?;
        }
    }
    edit_scene(|data| {
        let mut changed = false;
        if let Some(sources) = data.get_mut("sources").and_then(Value::as_array_mut) {
            for token in sources.iter_mut() {
                if let Some(source) = token.as_object_mut()
                    && transform::apply_separate_track_mixers(source)
                {
                    changed = true;
                }
            }
        }
        changed
    })
}

// adds the rnnoise filter the bundled scene ships to the microphone, unless it already has a noise suppression filter -- one that was switched off is a choice and stays off
fn enable_mic_noise_suppression() -> Result<bool, SetupError> {
    let filter = bundled_noise_filter()?;
    edit_scene(|data| {
        let Some(sources) = data.get_mut("sources").and_then(Value::as_array_mut) else {
            return false;
        };
        for token in sources.iter_mut() {
            let Some(source) = token.as_object_mut() else {
                continue;
            };
            if source.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_MIC_SOURCE_NAME) {
                continue;
            }
            if !source.get("filters").is_some_and(Value::is_array) {
                source.insert("filters".into(), Value::Array(Vec::new()));
            }
            let filters = source.get_mut("filters").and_then(Value::as_array_mut).unwrap();
            let has_noise = filters.iter().filter_map(Value::as_object).any(|f| {
                f.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.starts_with(OVERLAY_SCENE_MIC_NOISE_FILTER_KIND_PREFIX))
                    || f.get("versioned_id")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.starts_with(OVERLAY_SCENE_MIC_NOISE_FILTER_KIND_PREFIX))
            });
            if has_noise {
                return false;
            }
            filters.insert(0, filter.clone());
            return true;
        }
        false
    })
}

// the filter as the scene of this build ships it, so a new install and an updated one end up with the very same one
fn bundled_noise_filter() -> Result<Value, SetupError> {
    let bundled = config::obs_assets_dir()?
        .join("basic")
        .join("scenes")
        .join("Untitled.json");
    if !bundled.is_file() {
        let pstr = bundled.display().to_string();
        return Err(setup_locale::error(
            "setup.theSceneInTheSetupIsMissing",
            &[("path", pstr.as_str())],
        ));
    }
    let raw = config::read_text_file_flexible(&bundled)?;
    let data: Value = serde_json::from_str(&raw)?;
    if let Some(sources) = data.get("sources").and_then(Value::as_array) {
        for source in sources.iter().filter_map(Value::as_object) {
            if source.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_MIC_SOURCE_NAME) {
                continue;
            }
            if let Some(filters) = source.get("filters").and_then(Value::as_array) {
                for filter in filters {
                    if filter.get("name").and_then(Value::as_str)
                        == Some(OVERLAY_SCENE_MIC_NOISE_FILTER_NAME)
                    {
                        return Ok(filter.clone());
                    }
                }
            }
        }
    }
    Err(setup_locale::error(
        "setup.theSceneInTheSetupHasNoFilter",
        &[("filter", OVERLAY_SCENE_MIC_NOISE_FILTER_NAME)],
    ))
}

// runs the edit on the scene collection of replaykit and saves it when the edit says it changed something; no scene file means there is nothing to edit
fn edit_scene(edit: impl FnOnce(&mut Map<String, Value>) -> bool) -> Result<bool, SetupError> {
    let path = scene_path();
    if !path.is_file() {
        return Ok(true);
    }
    let raw = config::read_text_file_flexible(&path)?;
    let mut val: Value = serde_json::from_str(&raw)?;
    if let Some(obj) = val.as_object_mut()
        && edit(obj)
    {
        write_text(&path, &format!("{}\n", serde_json::to_string_pretty(&val)?))?;
    }
    Ok(true)
}
