// the routes of the clip buffer the plugin reports and saves, the replay buffer and recording, and the encoders obs loaded
use crate::clips::clip_buffer;
use crate::http::{RouteRequest, response};
use crate::locales;
use crate::obs_request;
use crate::pipe_client;
use crate::settings::{gpu_drivers, schema};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

// answers the request when its path is one of these routes; None when it is not
pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();

    // the plugin, which owns the disk clip buffer, says whether it runs; once on every change and again with each settings read, so a helper that restarted learns it as soon as it connects to the pipe
    if path == "/clip-buffer/state" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        clip_buffer::report_disk_state(
            r.q_flag("active"),
            r.q_flag("retained"),
            &r.q("clipStamp", ""),
        );
        response::send_json(r.stream, 200, &json!({ "ok": true }));
        return Some(false);
    }

    // the plugin says a clip press started a save, or that one ended before it reached the helper
    if path == "/clip-buffer/saving" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let raw = if r.body().trim().is_empty() { "{}" } else { r.body() };
        let Ok(body) = serde_json::from_str::<Value>(raw) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("helper.theSaveNoticeWasNotValid", &[]) }),
            );
            return Some(false);
        };
        let id = body.get("id").and_then(Value::as_i64).unwrap_or(-1);
        let st = body.get("state").and_then(Value::as_str).unwrap_or("");
        if id < 0 || (st != "start" && st != "failed") {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("helper.theSaveNoticeWasNotValid", &[]) }),
            );
            return Some(false);
        }
        if st == "start" {
            clip_buffer::mark_save_started(id);
        } else {
            clip_buffer::mark_save_ended(id, "");
        }
        response::send_json(r.stream, 200, &json!({ "ok": true }));
        return Some(false);
    }

    // the plugin hands over the pieces of the disk buffer that cover the clip, and they are joined into the clip itself
    if path == "/clip-buffer/save" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let raw = if r.body().trim().is_empty() { "{}" } else { r.body() };
        let Ok(body) = serde_json::from_str::<Value>(raw) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("helper.theSaveRequestWasNotValid", &[]) }),
            );
            return Some(false);
        };
        let result = clip_buffer::save_segments(&body);
        let ok = result.get("ok").and_then(Value::as_bool) == Some(true);
        response::send_json(r.stream, if ok { 200 } else { 409 }, &result);
        return Some(false);
    }

    // the plugin says which video encoders obs loaded, and which one of the profile it had to replace
    if path == "/encoders/report" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let raw = if r.body().trim().is_empty() { "{}" } else { r.body() };
        let Ok(body) = serde_json::from_str::<Value>(raw) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("helper.badReport", &[]) }),
            );
            return Some(false);
        };
        response::send_json(r.stream, 200, &gpu_drivers::report(&body));
        return Some(false);
    }

    if path == "/save-replay" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let result = obs_request::save_replay_buffer();
        let code = if result.ok {
            200
        } else if result.unavailable {
            503
        } else {
            409
        };
        response::send_json(r.stream, code, &result.to_json());
        return Some(false);
    }

    // start or stop clipping: toggles the obs replay buffer, or drives it to the state a state query names, which is what the queued clipping switch in Settings sends so that applying it twice, or after obs got there already, cannot undo it
    if path == "/obs/replay-buffer" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let want = r.q("state", "");
        if !want.is_empty() && want != "on" && want != "off" {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("helper.replayBufferStateMustBeOnOrOff", &[]) }),
            );
            return Some(false);
        }
        let status = obs_request::invoke("GetReplayBufferStatus", None, 3000);
        let active = status.ok
            && status
                .data
                .as_ref()
                .and_then(|d| d.get("outputActive"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let cancel_disk_recovery = want == "off"
            && schema::read_settings()
                .as_object()
                .is_some_and(|s| clip_buffer::effective_mode(s) == clip_buffer::DISK);
        if !want.is_empty() && status.ok && active == (want == "on") && !cancel_disk_recovery {
            response::send_json(r.stream, 200, &json!({ "ok": true, "active": active }));
            return Some(false);
        }
        if want == "on" || (want.is_empty() && status.ok && !active) {
            pipe_client::release_obs_outputs_and_wait(1500);
        }
        let req_type = match want.as_str() {
            "on" => "StartReplayBuffer",
            "off" => "StopReplayBuffer",
            _ => "ToggleReplayBuffer",
        };
        let res = obs_request::invoke(req_type, None, 3000);
        let mut body = res.to_json();
        if res.ok && !want.is_empty() {
            // the request only asks obs, which starts or stops its output a moment later: the answer waits for obs to get there and says what obs really did, so a page never shows a state that is still on its way
            let want_on = want == "on";
            let mut observed = want_on;
            let mut reached = false;
            let deadline = Instant::now() + Duration::from_millis(3000);
            loop {
                let now_res = obs_request::invoke("GetReplayBufferStatus", None, 3000);
                if now_res.ok {
                    if let Some(a) = now_res
                        .data
                        .as_ref()
                        .and_then(|d| d.get("outputActive"))
                        .and_then(Value::as_bool)
                    {
                        observed = a;
                    }
                    if observed == want_on {
                        reached = true;
                        break;
                    }
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            if let Some(obj) = body.as_object_mut() {
                obj.insert("active".into(), Value::Bool(observed));
                if !reached {
                    obj.insert("ok".into(), Value::Bool(false));
                    obj.insert(
                        "message".into(),
                        Value::String(if want_on {
                            locales::message("helper.obsDidNotStartTheReplay", &[])
                        } else {
                            locales::message("helper.obsDidNotStopTheReplay", &[])
                        }),
                    );
                }
            }
            response::send_json(r.stream, if reached { 200 } else { 409 }, &body);
            return Some(false);
        }
        if res.ok
            && let Some(obj) = body.as_object_mut()
        {
            let act = res
                .data
                .as_ref()
                .and_then(|d| d.get("outputActive"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            obj.insert("active".into(), Value::Bool(act));
        }
        let code = if res.ok {
            200
        } else if res.unavailable {
            503
        } else {
            409
        };
        response::send_json(r.stream, code, &body);
        return Some(false);
    }

    // "Start / Stop Recording" in the dock -- toggles OBS recording
    if path == "/obs/record" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let rec_status = obs_request::invoke("GetRecordStatus", None, 3000);
        let rec_active = rec_status
            .data
            .as_ref()
            .and_then(|d| d.get("outputActive"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if rec_status.ok && !rec_active {
            pipe_client::release_obs_outputs_and_wait(1500);
        }
        let res = obs_request::invoke("ToggleRecord", None, 3000);
        let mut body = res.to_json();
        if res.ok
            && let Some(obj) = body.as_object_mut()
        {
            let act = res
                .data
                .as_ref()
                .and_then(|d| d.get("outputActive"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            obj.insert("active".into(), Value::Bool(act));
        }
        let code = if res.ok {
            200
        } else if res.unavailable {
            503
        } else {
            409
        };
        response::send_json(r.stream, code, &body);
        return Some(false);
    }

    None
}
