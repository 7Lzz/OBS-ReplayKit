// the record tab of the editor: the microphone of the replaykit settings through the same chain the mic test uses (volume, noise suppression, the gate of input sensitivity), or another microphone as it comes in, written to a wav that becomes an import of the editor once it stops. one take at a time, kept alive by the page polling its level like the mic test
use crate::audio::{
    DEFAULT_MIC_ID, MicLoopback, SENSITIVITY_DEFAULT, SENSITIVITY_MAX, SENSITIVITY_MIN,
    VOLUME_MAX, is_valid_mic_id, mic_test_stop,
};
use crate::editor::{audio_imports, limits};
use crate::locales;
use crate::log;
use crate::settings::schema;
use crate::shared::audio_volume;
use crate::state::constants;
use crate::storage::file_util;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

const STAGING_PREFIX: &str = "voice-";
const WAV_NAME: &str = "voiceover.wav";

#[derive(Default)]
struct VoiceoverState {
    session: Option<Arc<MicLoopback>>,
    staging: Option<PathBuf>,
    wav: Option<PathBuf>,
    takes: i32,
}

fn gate() -> &'static Mutex<VoiceoverState> {
    static G: OnceLock<Mutex<VoiceoverState>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(VoiceoverState::default()))
}

fn fail(message: String) -> Value {
    json!({ "ok": false, "message": message })
}

fn discard_locked(st: &mut VoiceoverState) {
    if let Some(session) = st.session.take() {
        session.stop();
    }
    if let Some(staging) = st.staging.take()
        && staging.exists()
        && let Err(e) = fs::remove_dir_all(&staging)
    {
        log::write(&format!("Voiceover discard: {e}"));
    }
    st.wav = None;
}

// empty device uses the replaykit settings microphone chain; a picked device records raw without suppression or gate
pub fn start(device: &str) -> Value {
    let device_id: String;
    let mut gain = 1.0;
    let mut noise = false;
    let mut sensitivity = SENSITIVITY_MIN;

    if device.is_empty() {
        let settings = match schema::read_settings_checked() {
            Ok(s) => s,
            Err(e) => return fail(e),
        };
        let raw_id = settings
            .get("micDeviceId")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_MIC_ID);
        device_id = if is_valid_mic_id(raw_id) {
            raw_id.to_string()
        } else {
            DEFAULT_MIC_ID.to_string()
        };
        let vol = settings
            .get("micVolume")
            .and_then(Value::as_i64)
            .unwrap_or(100) as i32;
        gain = audio_volume::to_gain(vol.clamp(0, VOLUME_MAX)).unwrap_or(1.0);
        noise = settings
            .get("micNoiseSuppression")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let sens = settings
            .get("micInputSensitivity")
            .and_then(Value::as_i64)
            .unwrap_or(SENSITIVITY_DEFAULT as i64) as i32;
        sensitivity = sens.clamp(SENSITIVITY_MIN, SENSITIVITY_MAX);
    } else {
        if !is_valid_mic_id(device) {
            return fail(locales::message("common.thatMicrophoneIsNotValid", &[]));
        }
        device_id = device.to_string();
    }

    let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
    discard_locked(&mut st);
    // a mic test running at the same time would only meter the same microphone twice
    mic_test_stop();

    let staging = constants::scratch_dir().join(format!("{STAGING_PREFIX}{}", Uuid::new_v4().simple()));
    if let Err(e) = fs::create_dir_all(&staging) {
        discard_locked(&mut st);
        log::write(&format!("Voiceover start staging: {e}"));
        return fail(e.to_string());
    }
    let wav = staging.join(WAV_NAME);
    st.staging = Some(staging);
    st.wav = Some(wav.clone());

    match MicLoopback::start(&device_id, gain, noise, sensitivity, false, Some(wav)) {
        Ok(session) => {
            st.session = Some(session);
            json!({ "ok": true })
        }
        Err(err) => {
            discard_locked(&mut st);
            fail(err)
        }
    }
}

pub fn level() -> Value {
    let st = gate().lock().unwrap_or_else(|e| e.into_inner());
    let Some(ref session) = st.session else {
        return json!({ "ok": true, "running": false });
    };
    // a take ends at the longest duration the record tab offers so one left running stops cleanly
    if session.is_running() && session.recorded_seconds() >= limits::VOICEOVER_SECONDS_MAX as f64 {
        session.stop();
    }
    let lv = session.read_level();
    let running = session.is_running();
    let ended = if running {
        Value::Null
    } else {
        match session.end_reason() {
            Some(r) => Value::String(r),
            None => Value::Null,
        }
    };
    json!({
        "ok": true,
        "running": running,
        "peak": (lv.peak * 10_000.0).round_ties_even() / 10_000.0,
        "seconds": (session.recorded_seconds() * 100.0).round_ties_even() / 100.0,
        "ended": ended,
    })
}

// keep turns the take into an audio import; takes shorter than a third of a second are discarded
pub fn stop(keep: bool) -> Value {
    let (wav, staging, label, seconds) = {
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = st.session.take() else {
            return fail(locales::message("editor.nothingIsBeingRecorded", &[]));
        };
        session.stop();
        let seconds = session.recorded_seconds();
        let has_wav = st.wav.as_ref().is_some_and(|p| p.is_file());
        if !keep || seconds < 0.3 || !has_wav {
            discard_locked(&mut st);
            return json!({ "ok": true, "kept": false });
        }
        let wav = st.wav.take().unwrap();
        let staging = st.staging.take().unwrap();
        st.takes += 1;
        let take_num = st.takes;
        let label = locales::message("editor.voiceoverTake", &[("number", take_num.to_string())]);
        (wav, staging, label, seconds)
    };
    let import = audio_imports::begin_from_recording(wav, staging, label);
    json!({
        "ok": true,
        "kept": true,
        "seconds": (seconds * 100.0).round_ties_even() / 100.0,
        "import": import,
    })
}

fn is_guid_n(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn remove_abandoned_takes() {
    let scratch = constants::scratch_dir();
    if !scratch.is_dir() || file_util::is_reparse_point(&scratch) {
        return;
    }
    if let Some(parent) = scratch.parent()
        && file_util::is_reparse_point(parent)
    {
        return;
    }
    let Ok(entries) = fs::read_dir(&scratch) else {
        return;
    };
    for entry in entries.flatten() {
        let folder = entry.path();
        if !folder.is_dir() || file_util::is_reparse_point(&folder) {
            continue;
        }
        let Some(name) = folder.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix(STAGING_PREFIX) else {
            continue;
        };
        if !is_guid_n(rest) {
            continue;
        }
        let wav = folder.join(WAV_NAME);
        if wav.is_file() && !file_util::is_reparse_point(&wav)
            && let Err(e) = fs::remove_file(&wav) {
                log::write(&format!("Voiceover startup cleanup: {e}"));
                continue;
            }
        let empty = fs::read_dir(&folder)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if empty && let Err(e) = fs::remove_dir(&folder) {
            log::write(&format!("Voiceover startup cleanup: {e}"));
        }
    }
}
