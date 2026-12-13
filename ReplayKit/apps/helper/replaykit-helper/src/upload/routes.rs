// HTTP routes for Streamable account, profile picture, uploads, links and compressed uploads
use crate::done_popups;
use crate::http::RouteRequest;
use crate::http::response;
use crate::locales;
use crate::log;
use crate::parent_watchdog;
use crate::pipe_client;
use crate::state::{constants, state};
use crate::upload::auth;
use crate::upload::clip_support;
use crate::upload::compressed_worker;
use crate::upload::profile_picture::{self, SaveError};
use crate::upload::sign_in;
use crate::upload::upload_state;
use crate::upload::uploader;
use crate::win32;
use regex::Regex;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

fn images_filter() -> String {
    format!(
        "{}|*.png;*.jpg;*.jpeg;*.bmp;*.gif|{}|*.*",
        locales::message("common.images", &[]),
        locales::message("helper.allFiles", &[])
    )
}

pub fn handle_account_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/signin-windows-status" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            let owner_pid = parent_watchdog::get_parent_pid();
            let overlay_google = r.q_flag("overlay");
            let json_arr = win32::list_sign_in_windows(owner_pid, false, overlay_google);
            let icon = sign_in::resolve_settings_icon_path();
            win32::style_sign_in_windows(if icon.is_file() { Some(icon.as_path()) } else { None });
            let h = response::no_store_headers(&[("Content-Type", "application/json")]);
            response::send_bytes(r.stream, 200, "OK", &h, json_arr.as_bytes());
            Some(false)
        }
        "/close-signin-windows" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let owner_pid = parent_watchdog::get_parent_pid();
            let titles = [
                "about:blank",
                "Sign In - Google Accounts",
                "Sign in - Google Accounts",
                "Signing in to Streamable",
                "Dashboard - Streamable",
                "Log in - Streamable",
                "Sign in to Streamable - Streamable",
                "Streamable | ",
            ];
            let closed = win32::close_windows_by_title(&titles, owner_pid, false);
            win32::reset_sign_in_window_style_cache();
            log::write(&format!(
                "/close-signin-windows: closed {closed} window(s) under OBS pid={owner_pid}"
            ));
            response::send_json(r.stream, 200, &json!({ "ok": true, "closed": closed }));
            Some(false)
        }
        "/me" => {
            let (signed_in, username, plan, size_cap) = {
                let a = state().auth.lock().unwrap_or_else(|e| e.into_inner());
                (a.signed_in, a.username.clone(), a.plan.clone(), a.size_cap)
            };
            let masked = constants::get_masked_identity(&username);
            response::send_json(
                r.stream,
                200,
                &json!({
                    "signedIn": signed_in,
                    "username": "",
                    "displayName": if signed_in { locales::message("common.signedIn", &[]) } else { String::new() },
                    "maskedUsername": if signed_in { masked } else { String::new() },
                    "plan": plan,
                    "sizeCap": size_cap,
                    "maxUploadBytes": auth::get_effective_upload_cap(),
                    "maxDurationSec": if auth::subject_to_streamable_duration_limit() { constants::STREAMABLE_FREE_MAX_DURATION_SEC } else { 0 },
                    "retentionDays": constants::get_effective_retention_days(),
                    "picture": profile_picture::version(),
                }),
            );
            Some(false)
        }
        "/profile-picture" => {
            let picture = if !profile_picture::is_hidden() {
                let p = profile_picture::file_path();
                if p.is_file() {
                    match fs::read(&p) {
                        Ok(bytes) => Some(bytes),
                        Err(e) => {
                            log::write(&format!("/profile-picture read: {e}"));
                            None
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let Some(bytes) = picture else {
                response::send_json(r.stream, 404, &json!({ "ok": false }));
                return Some(false);
            };
            let h = response::no_store_headers(&[("Content-Type", "image/png")]);
            response::send_bytes(r.stream, 200, "OK", &h, &bytes);
            Some(false)
        }
        "/profile-picture/pick" | "/profile-picture/clear" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            if path == "/profile-picture/clear" {
                if let Err(e) = profile_picture::clear() {
                    log::write(&format!("{path}: {e}"));
                    response::send_json(
                        r.stream,
                        200,
                        &json!({ "ok": false, "message": locales::message("common.thatFileCouldNotBeUsed", &[]) }),
                    );
                    return Some(false);
                }
            } else {
                let picked = crate::hooks::pick_path(false, &images_filter(), "");
                if picked.is_empty() {
                    response::send_json(
                        r.stream,
                        200,
                        &json!({ "ok": true, "changed": false, "picture": profile_picture::version() }),
                    );
                    return Some(false);
                }
                if let Err(err) = profile_picture::save(Path::new(&picked)) {
                    let msg = match err {
                        SaveError::InvalidData(m) => {
                            log::write(&format!("{path}: InvalidData: {m}"));
                            m
                        }
                        SaveError::Other(m) => {
                            log::write(&format!("{path}: {m}"));
                            locales::message("common.thatFileCouldNotBeUsed", &[])
                        }
                    };
                    response::send_json(r.stream, 200, &json!({ "ok": false, "message": msg }));
                    return Some(false);
                }
            }
            pipe_client::send_account_changed();
            response::send_json(
                r.stream,
                200,
                &json!({ "ok": true, "changed": true, "picture": profile_picture::version() }),
            );
            Some(false)
        }
        "/logout" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            auth::streamable_background_logout();
            let cleared = crate::upload::clear_auth_and_profile();
            clip_support::invalidate_clips_cache();
            if !cleared {
                let msg = locales::message("share.signInCouldNotBeCleared", &[]);
                done_popups::show(
                    "warning",
                    &locales::message("common.signOut", &[]),
                    Some(json!({ "text": msg })),
                );
                response::send_json(r.stream, 500, &json!({ "ok": false, "message": msg }));
                return Some(false);
            }
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/import-session" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let mut status = if r.q_flag("start") {
                sign_in::open_or_get_status()
            } else {
                sign_in::get_status()
            };
            if status.get("signedIn").and_then(Value::as_bool) == Some(true) {
                clip_support::invalidate_clips_cache();
            }
            if let Some(obj) = status.as_object_mut() {
                obj.insert("maxUploadBytes".into(), json!(auth::get_effective_upload_cap()));
                obj.insert(
                    "maxDurationSec".into(),
                    json!(if auth::subject_to_streamable_duration_limit() {
                        constants::STREAMABLE_FREE_MAX_DURATION_SEC
                    } else {
                        0
                    }),
                );
                obj.insert("retentionDays".into(), json!(constants::get_effective_retention_days()));
            }
            let ok = status.get("ok").and_then(Value::as_bool) == Some(true);
            response::send_json(r.stream, if ok { 200 } else { 500 }, &status);
            Some(false)
        }
        _ => None,
    }
}

fn ready_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^https://streamable\.com/[A-Za-z0-9_-]+$").unwrap())
}

pub fn handle_share_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/upload-latest" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            match uploader::start_streamable_upload(None, None, None, false, None) {
                Ok(result) => {
                    log::write(&format!("/upload-latest -> {result}"));
                    let code = if result.get("ok").and_then(Value::as_bool) == Some(true) {
                        200
                    } else if result.get("busy").and_then(Value::as_bool) == Some(true) {
                        409
                    } else {
                        400
                    };
                    response::send_json(r.stream, code, &result);
                }
                Err(e) => {
                    log::write(&format!("/upload-latest threw: {e}"));
                    response::send_json(
                        r.stream,
                        500,
                        &json!({ "ok": false, "message": locales::message("share.helperErrorError", &[("error", e)]) }),
                    );
                }
            }
            Some(false)
        }
        "/upload" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let selected = clip_support::resolve_safe_clip_path(r.q_opt("file"), None);
            let Some(selected) = selected else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("common.badFilename", &[]) }),
                );
                return Some(false);
            };
            let quiet = r.q_flag("quiet");
            let name = selected.name.clone();
            match uploader::start_streamable_upload(Some(selected), None, None, quiet, None) {
                Ok(result) => {
                    log::write(&format!("/upload({name}) -> {result}"));
                    let code = if result.get("ok").and_then(Value::as_bool) == Some(true) {
                        200
                    } else if result.get("busy").and_then(Value::as_bool) == Some(true) {
                        409
                    } else {
                        400
                    };
                    response::send_json(r.stream, code, &result);
                }
                Err(e) => {
                    log::write(&format!("/upload threw: {e}"));
                    response::send_json(
                        r.stream,
                        500,
                        &json!({ "ok": false, "message": locales::message("share.helperErrorError", &[("error", e)]) }),
                    );
                }
            }
            Some(false)
        }
        "/internal/clip-ready" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let ready_url = r.q("url", "");
            if ready_url_re().is_match(&ready_url) {
                let name = r.q("name", "");
                let copied = r.q("copied", "1") != "0";
                uploader::show_upload_toast(&ready_url, &name, copied);
            }
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/delete-upload" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let ct = r.req.header("content-type").unwrap_or("");
            if !ct.eq_ignore_ascii_case("application/json") {
                response::send_plain(r.stream, 400, "JSON required");
                return Some(false);
            }
            let Ok(body) = serde_json::from_str::<Value>(r.body()) else {
                response::send_json(r.stream, 400, &json!({ "ok": false }));
                return Some(false);
            };
            let file_raw = body.get("file").and_then(Value::as_str);
            let Some(selected) = clip_support::resolve_safe_clip_path(file_raw, None) else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("common.badFilename", &[]) }),
                );
                return Some(false);
            };
            let expected_url = body.get("url").and_then(Value::as_str).unwrap_or("");
            let (code, message) = uploader::delete_streamable_upload(&selected, expected_url);
            response::send_json(
                r.stream,
                code,
                &json!({ "ok": code == 200, "message": message }),
            );
            Some(false)
        }
        "/remove-link" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let Some(selected) = clip_support::resolve_safe_clip_path(r.q_opt("file"), None) else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("common.badFilename", &[]) }),
                );
                return Some(false);
            };
            let removed = clip_support::remove_link(&selected.name, None, None);
            response::send_json(r.stream, if removed { 200 } else { 404 }, &json!({ "ok": removed }));
            Some(false)
        }
        "/cancel-upload" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let file = r.q("file", "");
            let req_id = r.q("requestId", "");
            let (ok, message) = upload_state::cancel_active_upload(&file, &req_id);
            response::send_json(r.stream, if ok { 200 } else { 409 }, &json!({ "ok": ok, "message": message }));
            Some(false)
        }
        "/compress" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let Some(selected) = clip_support::resolve_safe_clip_path(r.q_opt("file"), None) else {
                response::send_json(
                    r.stream,
                    404,
                    &json!({ "ok": false, "message": locales::message("common.clipNotFound", &[]) }),
                );
                return Some(false);
            };
            if !selected.full.is_file() {
                response::send_json(
                    r.stream,
                    404,
                    &json!({ "ok": false, "message": locales::message("common.clipNotFound", &[]) }),
                );
                return Some(false);
            }
            match compressed_worker::start_compressed_streamable_upload(&selected) {
                Ok(result) => {
                    log::write(&format!("/compress({}) -> {result}", selected.name));
                    let code = if result.get("ok").and_then(Value::as_bool) == Some(true) {
                        200
                    } else if result.get("busy").and_then(Value::as_bool) == Some(true) {
                        409
                    } else {
                        400
                    };
                    response::send_json(r.stream, code, &result);
                }
                Err(e) => {
                    log::write(&format!("/compress threw: {e}"));
                    response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                }
            }
            Some(false)
        }
        _ => None,
    }
}
