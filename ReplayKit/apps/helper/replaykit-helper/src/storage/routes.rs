// HTTP routes behind the storage card: summary, temp cleanup, oldest-clip trim plan/apply, storage modal open/close, and batch compression
use crate::http::{RouteRequest, response};
use crate::locales;
use crate::pipe_client;
use crate::storage::storage_ops;
use serde_json::{Value, json};

pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/storage/summary" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            let payload = storage_ops::get_summary_payload(r.q_flag("fresh"));
            Some(response::send_json_ka(r.stream, r.req, 200, &payload))
        }
        "/storage/clear-temp" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &storage_ops::clear_temp());
            crate::http::events::emit("storage");
            Some(false)
        }
        "/storage/open" | "/storage/close" | "/storage/trim-apply" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            if path == "/storage/open" {
                pipe_client::send_open_storage();
                response::send_json(r.stream, 200, &json!({ "ok": true }));
            } else if path == "/storage/close" {
                pipe_client::send_close_storage();
                response::send_json(r.stream, 200, &json!({ "ok": true }));
            } else {
                let token = r.q("token", "");
                match storage_ops::apply_trim(&token) {
                    Ok(applied) => {
                        let ok = applied.get("ok").and_then(Value::as_bool) == Some(true);
                        if ok {
                            crate::http::events::emit("storage");
                            crate::http::events::emit("clips");
                        }
                        response::send_json(r.stream, if ok { 200 } else { 409 }, &applied);
                    }
                    Err(e) => {
                        response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                    }
                }
            }
            Some(false)
        }
        "/storage/compress-candidates" | "/storage/compress-status" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            if path == "/storage/compress-status" {
                return Some(response::send_json_ka(
                    r.stream,
                    r.req,
                    200,
                    &storage_ops::get_compress_payload(),
                ));
            } else {
                let favs = r.q_flag("favorites");
                let limit = r.q("limit", "").parse::<i32>().unwrap_or(0);
                match storage_ops::get_compress_candidates(favs, limit) {
                    Ok(res) => response::send_json(r.stream, 200, &res),
                    Err(e) => response::send_json(r.stream, 500, &json!({ "ok": false, "message": e })),
                }
            }
            Some(false)
        }
        "/storage/compress-start" | "/storage/compress-cancel" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            if path == "/storage/compress-cancel" {
                response::send_json(r.stream, 200, &storage_ops::cancel_compress());
                crate::http::events::emit("jobs");
                crate::http::events::emit("storage");
            } else {
                let raw = r.body().trim();
                let body: Value = if raw.is_empty() {
                    json!({})
                } else {
                    match serde_json::from_str(raw) {
                        Ok(v) => v,
                        Err(e) => {
                            response::send_json(r.stream, 500, &json!({ "ok": false, "message": e.to_string() }));
                            return Some(false);
                        }
                    }
                };
                if let Some(m) = body.get("mode")
                    && !m.is_null()
                    && !m.is_string()
                {
                    response::send_json(
                        r.stream,
                        400,
                        &json!({ "ok": false, "message": locales::message("storage.compressionModeMustBeAString", &[]) }),
                    );
                    return Some(false);
                }
                let clips = body.get("clips").and_then(Value::as_array);
                let mode = body.get("mode").and_then(Value::as_str);
                let started = storage_ops::start_compress(clips, mode);
                let ok = started.get("ok").and_then(Value::as_bool) == Some(true);
                if ok {
                    crate::http::events::emit("jobs");
                    crate::http::events::emit("storage");
                }
                response::send_json(r.stream, if ok { 200 } else { 409 }, &started);
            }
            Some(false)
        }
        "/storage/trim-plan" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            match storage_ops::get_trim_plan_payload() {
                Ok(payload) => response::send_json(r.stream, 200, &payload),
                Err(e) => response::send_json(r.stream, 500, &json!({ "ok": false, "message": e })),
            }
            Some(false)
        }
        _ => None,
    }
}
