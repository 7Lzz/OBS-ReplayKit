// http routes for microphone test, audio mutes and recording audio apps
use crate::audio::audio_apps;
use crate::audio::mic_test;
use crate::http::{RouteRequest, response};
use crate::locales;
use crate::obs_request;
use crate::shared_values::{
    OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME, OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME,
    OVERLAY_SCENE_MIC_SOURCE_NAME,
};
use serde_json::{Value, json};

trait IntoValueResult {
    fn into_value_result(self) -> Result<Value, String>;
}

impl IntoValueResult for Value {
    fn into_value_result(self) -> Result<Value, String> {
        Ok(self)
    }
}

impl IntoValueResult for Result<Value, String> {
    fn into_value_result(self) -> Result<Value, String> {
        self
    }
}

pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/mic/devices" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &mic_test::get_devices_payload());
            Some(false)
        }
        "/mic/test/start" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let Ok(volume) = r.q("volume", "").parse::<i32>() else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.volumeMustBeANumber", &[]) }),
                );
                return Some(false);
            };
            let Ok(gate) = r.q("gate", "").parse::<i32>() else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.inputSensitivityMustBeANumber", &[]) }),
                );
                return Some(false);
            };
            let noise_flag = r.q("ns", "");
            if noise_flag != "0" && noise_flag != "1" {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.noiseSuppressionMustBe0Or", &[]) }),
                );
                return Some(false);
            }
            let playback_flag = r.q("playback", "1");
            if playback_flag != "0" && playback_flag != "1" {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.playbackMustBe0Or1", &[]) }),
                );
                return Some(false);
            }
            let device = r.q("device", "");
            let started = mic_test::start(&device, volume, noise_flag == "1", gate, playback_flag == "1");
            let code = if started.get("ok").and_then(Value::as_bool) == Some(true) { 200 } else { 400 };
            response::send_json(r.stream, code, &started);
            Some(false)
        }
        "/mic/test/params" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let Ok(volume) = r.q("volume", "").parse::<i32>() else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.volumeMustBeANumber", &[]) }),
                );
                return Some(false);
            };
            let Ok(gate) = r.q("gate", "").parse::<i32>() else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.inputSensitivityMustBeANumber", &[]) }),
                );
                return Some(false);
            };
            let noise_flag = r.q("ns", "");
            if noise_flag != "0" && noise_flag != "1" {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.noiseSuppressionMustBe0Or", &[]) }),
                );
                return Some(false);
            }
            let session = r.q("session", "");
            let changed = mic_test::set_params(&session, volume, noise_flag == "1", gate);
            let code = if changed.get("ok").and_then(Value::as_bool) == Some(true) { 200 } else { 400 };
            response::send_json(r.stream, code, &changed);
            Some(false)
        }
        "/mic/test/level" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            let session = r.q("session", "");
            response::send_json(r.stream, 200, &mic_test::read_level(&session));
            Some(false)
        }
        "/mic/test/stop" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let session = r.q("session", "");
            response::send_json(r.stream, 200, &mic_test::stop_session(&session));
            Some(false)
        }
        "/audio-mute" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let body_str = if r.body().trim().is_empty() { "{}" } else { r.body() };
            let body = match serde_json::from_str::<Value>(body_str) {
                Ok(v) => v,
                Err(e) => {
                    response::send_json(r.stream, 500, &json!({ "ok": false, "message": e.to_string() }));
                    return Some(false);
                }
            };
            let input_name = match body.get("input").and_then(Value::as_str) {
                Some("mic") => Some(OVERLAY_SCENE_MIC_SOURCE_NAME),
                Some("desktop") => Some(OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME),
                Some("discord") => Some(OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME),
                _ => None,
            };
            let muted = body.get("muted").and_then(Value::as_bool);
            let (Some(input_name), Some(muted)) = (input_name, muted) else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.expectedInputMicDesktopOrDiscord", &[]) }),
                );
                return Some(false);
            };
            let res = obs_request::invoke(
                "SetInputMute",
                Some(&json!({ "inputName": input_name, "inputMuted": muted })),
                3000,
            );
            let code = if res.ok {
                200
            } else if res.unavailable {
                503
            } else {
                409
            };
            response::send_json(r.stream, code, &res.to_json());
            Some(false)
        }
        "/audio/apps" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            match IntoValueResult::into_value_result(crate::settings::read_settings()) {
                Ok(current) => {
                    let mode = if current.get("recordingAudioMode").and_then(Value::as_str) == Some("specific") {
                        "specific"
                    } else {
                        "all"
                    };
                    let choices = current.get("recordingAudioApps").and_then(Value::as_object);
                    response::send_json(r.stream, 200, &audio_apps::get_apps_payload(mode, choices));
                }
                Err(e) => {
                    response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                }
            }
            Some(false)
        }
        "/audio/app-icon" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            let exe = r.q("exe", "");
            match audio_apps::get_icon_png(&exe) {
                Some(png) => {
                    let headers = response::no_store_headers(&[("Content-Type", "image/png")]);
                    response::send_bytes(r.stream, 200, "OK", &headers, &png);
                }
                None => {
                    response::send_json(r.stream, 404, &json!({ "ok": false }));
                }
            }
            Some(false)
        }
        _ => None,
    }
}
