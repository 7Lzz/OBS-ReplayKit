// http-facing mic test session controller
use crate::audio::audio_apps;
use crate::audio::mic_audio::{
    DEFAULT_MIC_ID, MAX_RUN_MINUTES, MicLoopback, default_mic_name, is_valid_mic_id,
    list_active_mics,
};
use crate::locales;
use crate::log;
use crate::shared::audio_volume;
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex, OnceLock};

pub const VOLUME_MAX: i32 = audio_volume::MAX;
pub const SENSITIVITY_MIN: i32 = -96;
pub const SENSITIVITY_MAX: i32 = 0;
pub const SENSITIVITY_DEFAULT: i32 = -50;

#[derive(Default)]
struct MicTestState {
    session: Option<Arc<MicLoopback>>,
    session_id: Option<String>,
}

fn gate() -> &'static Mutex<MicTestState> {
    static GATE: OnceLock<Mutex<MicTestState>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(MicTestState::default()))
}

fn fail(message: &str) -> Value {
    json!({ "ok": false, "message": message })
}

fn level_json(
    active: bool,
    playback: bool,
    peak: f64,
    gate_peak: f64,
    rms: f64,
    message: &str,
) -> Value {
    json!({
        "ok": true,
        "active": active,
        "playback": playback,
        "peak": peak,
        "gatePeak": gate_peak,
        "rms": rms,
        "message": message,
    })
}

fn end_message(reason: Option<&str>) -> String {
    match reason {
        None | Some("") | Some("stopped") | Some("idle") | Some("ended") => String::new(),
        Some("time limit") => {
            let mins = MAX_RUN_MINUTES.to_string();
            locales::message("settings.micTestTimeLimit", &[("minutes", mins.clone())])
        }
        Some(other) => other.to_string(),
    }
}

fn stop_locked(st: &mut MicTestState) {
    let session = st.session.take();
    st.session_id = None;
    if let Some(s) = session {
        s.stop();
    }
}

fn is_current(st: &MicTestState, id: &str) -> bool {
    st.session.is_some() && st.session_id.as_deref() == Some(id)
}

pub fn get_devices_payload() -> Value {
    let default_name = default_mic_name();
    let devices = match list_active_mics() {
        Ok(list) => list,
        Err(err) => {
            log::write(&format!("MicTest.GetDevicesPayload: {err}"));
            return fail(&locales::message(
                "settings.couldNotListMicrophonesError",
                &[("error", err.clone())],
            ));
        }
    };

    let mut options: Vec<Value> = Vec::with_capacity(devices.len() + 1);
    let mut first = Map::new();
    first.insert("value".into(), Value::String(DEFAULT_MIC_ID.into()));
    first.insert(
        "label".into(),
        Value::String(locales::message("settings.default", &[])),
    );
    if let Some(ref name) = default_name
        && !name.is_empty()
    {
        first.insert("blurb".into(), Value::String(name.clone()));
    }
    options.push(Value::Object(first));

    for dev in devices {
        options.push(json!({ "value": dev.id, "label": dev.name }));
    }
    json!({ "ok": true, "devices": options })
}

pub fn start(
    device_id: &str,
    volume_percent: i32,
    noise_suppression: bool,
    sensitivity_db: i32,
    playback: bool,
) -> Value {
    if !is_valid_mic_id(device_id) {
        return fail(&locales::message("common.thatMicrophoneIsNotValid", &[]));
    }
    if !(0..=VOLUME_MAX).contains(&volume_percent) {
        let vmax = VOLUME_MAX.to_string();
        return fail(&locales::message(
            "settings.volumeMustBeBetween0And",
            &[("VolumeMax", vmax.clone())],
        ));
    }
    if !(SENSITIVITY_MIN..=SENSITIVITY_MAX).contains(&sensitivity_db) {
        let smin = SENSITIVITY_MIN.to_string();
        let smax = SENSITIVITY_MAX.to_string();
        return fail(&locales::message(
            "settings.inputSensitivityMustBeBetweenSensitivitymin",
            &[("SensitivityMin", smin.clone()), ("SensitivityMax", smax.clone())],
        ));
    }

    let resolved_id = if device_id != DEFAULT_MIC_ID {
        let active = match list_active_mics() {
            Ok(list) => list,
            Err(err) => {
                log::write(&format!("MicTest.Start: {err}"));
                return fail(&locales::message(
                    "settings.couldNotStartTheMicrophoneTest",
                    &[("error", err.clone())],
                ));
            }
        };
        match active
            .into_iter()
            .find(|d| d.id.eq_ignore_ascii_case(device_id))
        {
            Some(m) => m.id,
            None => return fail(&locales::message("settings.thatMicrophoneIsNotConnected", &[])),
        }
    } else {
        DEFAULT_MIC_ID.to_string()
    };

    // only playback makes sound from this process, so only playback needs the desktop audio exclusion
    if playback {
        audio_apps::ensure_desktop_audio_exclusions();
    }

    let gain = match audio_volume::to_gain(volume_percent) {
        Ok(g) => g,
        Err(e) => return fail(&e),
    };

    let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
    stop_locked(&mut st);
    match MicLoopback::start(&resolved_id, gain, noise_suppression, sensitivity_db, playback, None) {
        Ok(session) => {
            let sid = uuid::Uuid::new_v4().simple().to_string();
            st.session = Some(session);
            st.session_id = Some(sid.clone());
            json!({ "ok": true, "session": sid })
        }
        Err(err) => fail(&err),
    }
}

pub fn set_params(id: &str, volume_percent: i32, noise_suppression: bool, sensitivity_db: i32) -> Value {
    if !(0..=VOLUME_MAX).contains(&volume_percent) {
        let vmax = VOLUME_MAX.to_string();
        return fail(&locales::message(
            "settings.volumeMustBeBetween0And",
            &[("VolumeMax", vmax.clone())],
        ));
    }
    if !(SENSITIVITY_MIN..=SENSITIVITY_MAX).contains(&sensitivity_db) {
        let smin = SENSITIVITY_MIN.to_string();
        let smax = SENSITIVITY_MAX.to_string();
        return fail(&locales::message(
            "settings.inputSensitivityMustBeBetweenSensitivitymin",
            &[("SensitivityMin", smin.clone()), ("SensitivityMax", smax.clone())],
        ));
    }
    let gain = match audio_volume::to_gain(volume_percent) {
        Ok(g) => g,
        Err(e) => return fail(&e),
    };
    let st = gate().lock().unwrap_or_else(|e| e.into_inner());
    if !is_current(&st, id) {
        return fail(&locales::message("settings.theMicrophoneTestIsNotRunning", &[]));
    }
    let Some(ref session) = st.session else {
        return fail(&locales::message("settings.theMicrophoneTestIsNotRunning", &[]));
    };
    if !session.is_running() {
        return fail(&locales::message("settings.theMicrophoneTestIsNotRunning", &[]));
    }
    session.set_params(gain, noise_suppression, sensitivity_db);
    json!({ "ok": true })
}

pub fn read_level(id: &str) -> Value {
    let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
    let Some(session) = st.session.clone() else {
        return level_json(false, false, 0.0, 0.0, 0.0, "");
    };
    if !is_current(&st, id) {
        return level_json(
            false,
            false,
            0.0,
            0.0,
            0.0,
            &locales::message("settings.theMicrophoneTestIsNotRunning", &[]),
        );
    }
    if !session.is_running() {
        st.session = None;
        let reason = session.end_reason();
        return level_json(false, session.playback(), 0.0, 0.0, 0.0, &end_message(reason.as_deref()));
    }
    let level = session.read_level();
    let mut payload = level_json(true, session.playback(), level.peak, level.gate_peak, level.rms, "");
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("volume".into(), json!(audio_volume::from_gain(session.gain()).unwrap_or(100)));
        obj.insert("gate".into(), json!(session.sensitivity_db()));
        obj.insert("ns".into(), json!(session.noise_suppression()));
    }
    payload
}

pub fn stop() {
    let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
    stop_locked(&mut st);
}

pub fn stop_session(id: &str) -> Value {
    let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
    if is_current(&st, id) {
        stop_locked(&mut st);
    }
    json!({ "ok": true })
}
