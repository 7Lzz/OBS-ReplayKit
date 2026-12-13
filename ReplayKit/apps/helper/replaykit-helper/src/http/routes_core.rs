// core HTTP routes: OBS request replies, app lifecycle, pages/assets, locales, SDK, window/shell actions, and notifications
use crate::config;
use crate::done_popups;
use crate::http::request::RouteRequest;
use crate::http::response;
use crate::locales;
use crate::log;
use crate::notifications;
use crate::obs_process;
use crate::obs_request;
use crate::parent_watchdog;
use crate::pipe_client;
use crate::playback_wake;
use crate::quick_actions;
use crate::sdk;
use crate::shared_values::{
    WINDOW_LAYOUT_CLIPS_MIN_HEIGHT, WINDOW_LAYOUT_CLIPS_MIN_WIDTH, WINDOW_LAYOUT_CLIPS_TITLE,
    WINDOW_LAYOUT_SETTINGS_MIN_HEIGHT, WINDOW_LAYOUT_SETTINGS_MIN_WIDTH,
    WINDOW_LAYOUT_SETTINGS_TITLE, WINDOW_LAYOUT_SETUP_MIN_HEIGHT, WINDOW_LAYOUT_SETUP_MIN_WIDTH,
    WINDOW_LAYOUT_SETUP_TITLE, WINDOW_LAYOUT_UPDATE_MIN_HEIGHT, WINDOW_LAYOUT_UPDATE_MIN_WIDTH,
    WINDOW_LAYOUT_UPDATE_TITLE,
};
use crate::state::{constants, state};
use crate::win32;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

// the route handlers in dispatch order; no two of them answer the same path
pub fn dispatch_all(r: &mut RouteRequest<'_>) -> Option<bool> {
    let handlers: &[fn(&mut RouteRequest<'_>) -> Option<bool>] = &[
        crate::games::routes::handle,
        handle_obs,
        handle_page,
        crate::clips::recording_routes::handle,
        crate::settings::routes::handle,
        crate::settings::program_preview::handle,
        crate::audio::audio_routes::handle,
        crate::discord::discord_routes::handle,
        handle_window,
        handle_notifications,
        crate::editor::routes::handle,
        crate::update::routes::handle,
        crate::upload::routes::handle_account_routes,
        crate::storage::routes::handle,
        handle_app,
        crate::clips::clip_routes::handle,
        crate::upload::routes::handle_share_routes,
        handle_sdk,
        handle_locale,
    ];
    handlers.iter().find_map(|h| h(r))
}

pub fn handle_obs(r: &mut RouteRequest<'_>) -> Option<bool> {
    if r.path() != "/obs/reply" {
        return None;
    }
    if r.method() != "POST" {
        response::send_plain(r.stream, 405, "POST required");
        return Some(false);
    }
    let id = r.q("id", "");
    let taken = obs_request::answer(&id, r.body());
    response::send_json(r.stream, if taken { 200 } else { 404 }, &json!({ "ok": taken }));
    Some(false)
}

pub fn handle_app(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/events" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            crate::http::events::serve_sse(r.stream);
            Some(false)
        }
        "/status" => {
            let mut status = crate::hooks::upload_status_snapshot();
            if let Some(obj) = status.as_object_mut() {
                obj.insert(
                    "streamableSignedIn".into(),
                    Value::Bool(state().auth.lock().unwrap_or_else(|e| e.into_inner()).signed_in),
                );
                obj.insert("clipSave".into(), crate::hooks::clip_save_status());
                obj.insert("clipFolders".into(), crate::hooks::clip_folders_status());
            }
            Some(response::send_json_ka(r.stream, r.req, 200, &status))
        }
        "/page-error" => {
            // OBS's CEF keeps the console of a dock to itself, so _page-errors.html sends the script errors of a page here
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let Ok(Value::Object(body)) = serde_json::from_str::<Value>(r.body()) else {
                response::send_json(r.stream, 400, &json!({ "ok": false }));
                return Some(false);
            };
            let page: String = body.get("page").and_then(Value::as_str).unwrap_or("").chars().take(200).collect();
            let message: String = body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(4000)
                .collect();
            let clean_msg = message.replace('\r', "").replace('\n', " | ");
            log::write_area(&format!("page error {page}: {clean_msg}"), "page", "");
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/open-log-folder" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let root = constants::log_dir();
            if !root.is_dir() {
                response::send_json(
                    r.stream,
                    404,
                    &json!({ "ok": false, "message": locales::message("helper.logFolderNotFound", &[]) }),
                );
                return Some(false);
            }
            let existing = win32::get_explorer_hwnd_for_path(&root);
            if existing != 0 {
                let focused = win32::focus_hwnd(existing);
                response::send_json(r.stream, 200, &json!({ "ok": true, "focused": focused }));
                return Some(false);
            }
            if win32::open_folder_in_explorer(&root) {
                response::send_json(r.stream, 200, &json!({ "ok": true, "focused": false }));
            } else {
                response::send_json(
                    r.stream,
                    500,
                    &json!({ "ok": false, "message": locales::message("helper.failedToOpenLogFolder", &[]) }),
                );
            }
            Some(false)
        }
        "/shutdown" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            response::send_plain(r.stream, 200, "bye");
            crate::hooks::stop_clip_folder_watcher();
            crate::hooks::stop_mic_test();
            state().shutdown.store(true, Ordering::Relaxed);
            Some(false)
        }
        "/restart-obs" => {
            // a detached restart process closes OBS, forces the same verified process if the normal close stalls, and starts OBS again once it has exited
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let close = match obs_process::CloseRequest::begin() {
                Ok(c) => c,
                Err(msg) => {
                    response::send_json(r.stream, 409, &json!({ "ok": false, "message": msg }));
                    return Some(false);
                }
            };
            response::send_json(
                r.stream,
                200,
                &json!({ "ok": true, "message": locales::message("helper.obsIsRestarting", &[]) }),
            );
            let _ = r.stream.shutdown(std::net::Shutdown::Both);
            close.run(&path, true, true);
            Some(false)
        }
        "/exit-obs/safety" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &json!({ "ok": true, "gracefulOnly": true }));
            Some(false)
        }
        "/exit-obs" => {
            // requests a normal exit; a stalled shutdown is reported without killing OBS
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let close = match obs_process::CloseRequest::begin() {
                Ok(c) => c,
                Err(msg) => {
                    response::send_json(r.stream, 409, &json!({ "ok": false, "message": msg }));
                    return Some(false);
                }
            };
            // setup forces the close itself when this one stalls, so a stall it asked for goes to the log and not the bell
            let notify = r.q("reason", "") != "setup";
            response::send_json(
                r.stream,
                200,
                &json!({ "ok": true, "message": locales::message("helper.obsIsClosing", &[]) }),
            );
            let _ = r.stream.shutdown(std::net::Shutdown::Both);
            close.run(&path, false, notify);
            Some(false)
        }
        "/restart-obs-clean" => {
            // clears the sign-in state and requests a normal restart before the unlocked profile is cleaned
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let close = match obs_process::CloseRequest::begin() {
                Ok(c) => c,
                Err(msg) => {
                    response::send_json(r.stream, 409, &json!({ "ok": false, "message": msg }));
                    return Some(false);
                }
            };
            // a restart that left the old sign-in behind would bring it straight back, so it does not go ahead
            if !crate::hooks::clear_auth_and_profile() {
                response::send_json(
                    r.stream,
                    500,
                    &json!({ "ok": false, "message": locales::message("share.signInCouldNotBeCleared", &[]) }),
                );
                return Some(false);
            }
            log::write("/restart-obs-clean: cleared ReplayKit's Streamable profile.");
            response::send_json(
                r.stream,
                200,
                &json!({ "ok": true, "message": locales::message("helper.obsWillRestartWithAClean", &[]) }),
            );
            let _ = r.stream.shutdown(std::net::Shutdown::Both);
            close.run(&path, true, true);
            Some(false)
        }
        _ => None,
    }
}

fn icon_route_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/icons/([A-Za-z0-9_-]+/[A-Za-z0-9_-]+\.(svg|png))$").unwrap())
}

fn font_route_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/fonts/([A-Za-z0-9_-]+\.ttf)$").unwrap())
}

pub fn handle_page(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    let framed = r.q_flag("embedded");
    match path.as_str() {
        "/" | "/controls.html" => { response::serve_html(r.stream, "controls.html", false, false); return Some(false); }
        "/controls_app.html" => { response::serve_html(r.stream, "controls_app.html", false, false); return Some(false); }
        "/clip-app.js" => { response::serve_dock_script(r.stream); return Some(false); }
        "/home-view" => { response::serve_html(r.stream, "home.html", framed, false); return Some(false); }
        "/clips-view" | "/clips.html" => {
            let page = if r.q_flag("home") { "home.html" } else { "clips.html" };
            response::serve_html(r.stream, page, framed, false);
            return Some(false);
        }
        "/popup-view" => { response::serve_html(r.stream, "popup.html", false, false); return Some(false); }
        "/editor-view" => { response::serve_html(r.stream, "editor.html", false, true); return Some(false); }
        "/settings-view" | "/settings.html" => { response::serve_html(r.stream, "settings.html", framed, false); return Some(false); }
        "/setup-view" | "/setup.html" => { response::serve_html(r.stream, "setup.html", framed, false); return Some(false); }
        "/shell-view" | "/shell.html" => { response::serve_html(r.stream, "shell.html", false, false); return Some(false); }
        "/update-prompt" | "/update-prompt.html" => { response::serve_html(r.stream, "update_prompt.html", false, false); return Some(false); }
        "/notifications-view" | "/notifications.html" => { response::serve_html(r.stream, "notifications.html", framed, false); return Some(false); }
        "/account-menu" | "/account-menu.html" => { response::serve_html(r.stream, "account-menu.html", framed, false); return Some(false); }
        "/quick-actions-view" | "/quick-actions.html" => { response::serve_html(r.stream, "quick-actions.html", framed, false); return Some(false); }
        "/hotkey-menu" | "/hotkey-menu.html" => { response::serve_html(r.stream, "hotkey-menu.html", framed, false); return Some(false); }
        "/storage-view" | "/storage.html" => { response::serve_html(r.stream, "storage.html", framed, false); return Some(false); }
        "/notification-reader-view" | "/notification-reader.html" => { response::serve_html(r.stream, "notification-reader.html", framed, false); return Some(false); }
        "/done-popup-view" | "/done-popup.html" => { response::serve_html(r.stream, "done-popup.html", framed, false); return Some(false); }
        "/sign-in-loader" => { response::serve_html(r.stream, "sign-in-loader.html", false, false); return Some(false); }
        "/update-art" => {
            let dock = config::get_dock_dir();
            for (candidate, ctype) in [
                ("update-art.webp", "image/webp"),
                ("update-art.png", "image/png"),
                ("update-art.svg", "image/svg+xml"),
            ] {
                let full = dock.join(candidate);
                if let Ok(bytes) = std::fs::read(&full) {
                    let h = response::no_store_headers(&[("Content-Type", ctype)]);
                    response::send_bytes(r.stream, 200, "OK", &h, &bytes);
                    return Some(false);
                }
            }
            response::send_json(r.stream, 404, &json!({ "ok": false }));
            return Some(false);
        }
        "/obs-icon.svg" | "/favicon.ico" => {
            let h = response::no_store_headers(&[("Content-Type", "image/svg+xml")]);
            response::send_bytes(r.stream, 200, "OK", &h, &crate::hooks::obs_icon_svg_bytes());
            return Some(false);
        }
        "/obs-icon.ico" => { response::serve_obs_icon(r.stream); return Some(false); }
        _ => {}
    }

    if let Some(caps) = icon_route_re().captures(&path) {
        let rel = &caps[1];
        let ext = &caps[2];
        let full = constants::app_icons_dir().join(rel);
        if let Ok(bytes) = std::fs::read(&full) {
            let ctype = if ext == "png" { "image/png" } else { "image/svg+xml" };
            let h = response::no_store_headers(&[("Content-Type", ctype)]);
            response::send_bytes(r.stream, 200, "OK", &h, &bytes);
        } else {
            response::send_json(r.stream, 404, &json!({ "ok": false }));
        }
        return Some(false);
    }

    if let Some(caps) = font_route_re().captures(&path) {
        let full = constants::app_fonts_dir().join(&caps[1]);
        if let Ok(bytes) = std::fs::read(&full) {
            let h = vec![
                ("Content-Type".into(), "font/ttf".into()),
                ("Cache-Control".into(), "max-age=86400".into()),
                ("Connection".into(), "close".into()),
            ];
            response::send_bytes(r.stream, 200, "OK", &h, &bytes);
        } else {
            response::send_json(r.stream, 404, &json!({ "ok": false }));
        }
        return Some(false);
    }

    None
}

pub fn handle_locale(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    if path != "/locale/messages.js" && path != "/locale/messages.json" {
        return None;
    }
    if r.method() != "GET" {
        response::send_plain(r.stream, 405, "GET required");
        return Some(false);
    }
    let code = r.q("lang", "");
    if !locales::is_available(&code) {
        response::send_json(
            r.stream,
            404,
            &json!({ "ok": false, "message": locales::message("common.unknownLanguage", &[]) }),
        );
        return Some(false);
    }
    let json_text = locales::inline_catalog(&code);
    let script = path == "/locale/messages.js";
    let body = if script {
        format!("window.RK_MESSAGES={json_text};")
    } else {
        json_text
    };
    let immutable = script && r.q("v", "") == locales::bundle_version(&code);
    let h = response::no_store_headers(&[
        (
            "Content-Type",
            if script {
                "application/javascript; charset=utf-8"
            } else {
                "application/json; charset=utf-8"
            },
        ),
        (
            "Cache-Control",
            if immutable {
                "private, max-age=31536000, immutable"
            } else {
                "no-store"
            },
        ),
    ]);
    response::send_bytes(r.stream, 200, "OK", &h, body.as_bytes());
    Some(false)
}

pub fn handle_sdk(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    if path != "/sdk" && path != "/sdk/run" && path != "/sdk/reply" {
        return None;
    }
    if !sdk::enabled() {
        response::send_json(
            r.stream,
            403,
            &json!({ "ok": false, "message": locales::message("helper.sdkModeIsOff", &[]) }),
        );
        return Some(false);
    }
    if path == "/sdk" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        response::send_json(r.stream, 200, &sdk::list());
        return Some(false);
    }
    if r.method() != "POST" {
        response::send_plain(r.stream, 405, "POST required");
        return Some(false);
    }
    if path == "/sdk/reply" {
        let taken = r
            .q("id", "")
            .parse::<i32>()
            .ok()
            .is_some_and(|id| sdk::answer(id, r.body()));
        response::send_json(r.stream, if taken { 200 } else { 404 }, &json!({ "ok": taken }));
        return Some(false);
    }
    let body = if r.body().trim().is_empty() { "{}" } else { r.body() };
    let Ok(Value::Object(call)) = serde_json::from_str::<Value>(body) else {
        response::send_json(
            r.stream,
            400,
            &json!({ "ok": false, "message": locales::message("helper.badJson2", &[]) }),
        );
        return Some(false);
    };
    let cmd = call.get("command").and_then(Value::as_str).unwrap_or("");
    let args = call.get("args").and_then(Value::as_object);
    response::send_json(r.stream, 200, &sdk::execute(cmd, args));
    Some(false)
}

fn settings_page_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z]{1,20}$").unwrap())
}

fn power_src_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,40}$").unwrap())
}

fn notify_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").unwrap())
}

pub fn handle_window(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/ui-confirm" => {
            // dock -> plugin bridge: the dock cannot draw a modal past its own panel, so it asks the native plugin to show a themed confirm over the whole dimmed OBS window. the plugin runs the matching action on OK.
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let kind = serde_json::from_str::<Value>(r.body())
                .ok()
                .and_then(|v| v.get("kind").and_then(Value::as_str).map(ToOwned::to_owned))
                .unwrap_or_default();
            if !matches!(
                kind.as_str(),
                "sharepreview-setup" | "streamable-relogin" | "restart-obs"
            ) {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.unknownConfirmKind", &[]) }),
                );
                return Some(false);
            }
            pipe_client::send_ui_confirm(&kind);
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/open-url" => {
            // target=_blank inside these docks opens a bare CEF popup, not the user's browser -- shelling out here hands it to whatever the OS has registered for https instead.
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let target = r.q("url", "");
            let allowed = !target.trim().is_empty()
                && !target.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"')
                && target.len() >= 8
                && target[..8].eq_ignore_ascii_case("https://")
                && {
                    let authority = target[8..].split(['/', '?', '#']).next().unwrap_or("");
                    if authority.is_empty() || authority.contains('@') {
                        false
                    } else {
                        let host = authority.split(':').next().unwrap_or("");
                        host.eq_ignore_ascii_case("github.com")
                            || host.eq_ignore_ascii_case("streamable.com")
                            || host.eq_ignore_ascii_case("www.streamable.com")
                    }
                };
            let ok = allowed && win32::shell_open(&target, None, None);
            response::send_json(r.stream, 200, &json!({ "ok": ok }));
            Some(false)
        }
        "/browse-file" | "/browse-folder" => {
            let folder = path == "/browse-folder";
            let default_filter = format!(
                "{}|*.ico;*.png;*.jpg;*.jpeg;*.bmp|{}|*.*",
                locales::message("helper.imagesIcoPngJpgBmp", &[]),
                locales::message("helper.allFiles", &[])
            );
            let filter = r.q("filter", &default_filter);
            let initial = r.q("initial", "");
            let picked = crate::hooks::pick_path(folder, &filter, &initial);
            response::send_json(r.stream, 200, &json!({ "ok": !picked.is_empty(), "path": picked }));
            Some(false)
        }
        "/focus-window" => {
            // server-side foreground-raise for an existing dock-spawned popup; window.focus() is unreliable inside CEF, so this uses Win32 SetForegroundWindow + AttachThreadInput
            let title = r.q("title", WINDOW_LAYOUT_CLIPS_TITLE);
            let focused = win32::focus_window(&title);
            response::send_json(r.stream, 200, &json!({ "ok": true, "focused": focused }));
            Some(false)
        }
        "/close-window" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let title = r.q("title", "");
            if title != WINDOW_LAYOUT_SETTINGS_TITLE
                && title != WINDOW_LAYOUT_UPDATE_TITLE
                && title != WINDOW_LAYOUT_SETUP_TITLE
            {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.unsupportedWindowTitle", &[]) }),
                );
                return Some(false);
            }
            // a page the clean layout embeds in the OBS window has no window of its own to close; the plugin puts the OBS window back on its home view
            if r.q_flag("embedded") && title != WINDOW_LAYOUT_UPDATE_TITLE {
                pipe_client::send_close_view(if title == WINDOW_LAYOUT_SETUP_TITLE { "setup" } else { "settings" });
                response::send_json(r.stream, 200, &json!({ "ok": true, "closed": 1 }));
                return Some(false);
            }
            // the update window runs in its own helper process rather than OBS, so pass 0 for owner to find it by title alone; settings and setup stay behind the OBS-family gate
            let owner = if title == WINDOW_LAYOUT_UPDATE_TITLE {
                0
            } else {
                parent_watchdog::get_parent_pid()
            };
            // settings and setup are only hidden by the plugin and shown again later, so their taskbar tab has to survive the close; only the update popup really goes away
            let closed = win32::close_windows_by_title(&[&title], owner, title == WINDOW_LAYOUT_UPDATE_TITLE);
            response::send_json(r.stream, 200, &json!({ "ok": true, "closed": closed }));
            Some(false)
        }
        "/window/fullscreen" => {
            let title = r.q("title", WINDOW_LAYOUT_CLIPS_TITLE);
            if r.q_flag("embedded") && title == WINDOW_LAYOUT_CLIPS_TITLE {
                pipe_client::send_clips_fullscreen(true);
                response::send_json(r.stream, 200, &json!({ "ok": true, "fullscreen": true }));
                return Some(false);
            }
            if title == WINDOW_LAYOUT_CLIPS_TITLE {
                pipe_client::send_clips_fullscreen(true);
            }
            let fs = win32::enter_obs_window_fullscreen(&title);
            if !fs && title == WINDOW_LAYOUT_CLIPS_TITLE {
                pipe_client::send_clips_fullscreen(false);
            }
            response::send_json(r.stream, 200, &json!({ "ok": true, "fullscreen": fs }));
            Some(false)
        }
        "/window/fullscreen/restore" => {
            let title = r.q("title", WINDOW_LAYOUT_CLIPS_TITLE);
            if r.q_flag("embedded") && title == WINDOW_LAYOUT_CLIPS_TITLE {
                pipe_client::send_clips_fullscreen(false);
                response::send_json(r.stream, 200, &json!({ "ok": true, "restored": true }));
                return Some(false);
            }
            let restored = win32::exit_obs_window_fullscreen(&title);
            if title == WINDOW_LAYOUT_CLIPS_TITLE {
                pipe_client::send_clips_fullscreen(false);
            }
            response::send_json(r.stream, 200, &json!({ "ok": true, "restored": restored }));
            Some(false)
        }
        "/window/resize" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let title = r.q("title", "");
            let (min_w, min_h) = if title == WINDOW_LAYOUT_SETTINGS_TITLE {
                (WINDOW_LAYOUT_SETTINGS_MIN_WIDTH, WINDOW_LAYOUT_SETTINGS_MIN_HEIGHT)
            } else if title == WINDOW_LAYOUT_CLIPS_TITLE {
                (WINDOW_LAYOUT_CLIPS_MIN_WIDTH, WINDOW_LAYOUT_CLIPS_MIN_HEIGHT)
            } else if title == WINDOW_LAYOUT_UPDATE_TITLE {
                (WINDOW_LAYOUT_UPDATE_MIN_WIDTH, WINDOW_LAYOUT_UPDATE_MIN_HEIGHT)
            } else if title == WINDOW_LAYOUT_SETUP_TITLE {
                (WINDOW_LAYOUT_SETUP_MIN_WIDTH, WINDOW_LAYOUT_SETUP_MIN_HEIGHT)
            } else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.unsupportedWindowTitle", &[]) }),
                );
                return Some(false);
            };
            let resizing = win32::begin_resize_window(&title, min_w, min_h, 2400, 1800);
            response::send_json(r.stream, 200, &json!({ "ok": true, "resizing": resizing }));
            Some(false)
        }
        "/shell/resize" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let edge = r.q("edge", "");
            if !matches!(edge.as_str(), "right" | "bottom" | "corner") {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.unknownEdge", &[]) }),
                );
                return Some(false);
            }
            let resizing = win32::obs_main_resizable() && pipe_client::send_shell_resize(&edge);
            response::send_json(r.stream, 200, &json!({ "ok": true, "resizing": resizing }));
            Some(false)
        }
        "/open-clips-window" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            pipe_client::send_open_clips();
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/open-settings-window" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let page = r.q("page", "");
            let clean = if settings_page_re().is_match(&page) { page.as_str() } else { "" };
            pipe_client::send_open_settings(clean);
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/open-setup-window" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            state().update_check.lock().unwrap_or_else(|e| e.into_inner()).setup_wizard_opened = true;
            pipe_client::send_open_setup();
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/shell/shown" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let view = r.q("view", "");
            if !matches!(view.as_str(), "home" | "clips" | "settings" | "setup") {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.unknownView2", &[]) }),
                );
                return Some(false);
            }
            pipe_client::send_view_shown(&view);
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/shell/ping" => {
            // the shell page answering a ping of the plugin, with the number the ping carried; the plugin reloads a page that stays silent, since a page whose renderer died stays blank until reloaded
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let n_raw = r.q("n", "");
            let parsed = if !n_raw.is_empty() && n_raw.bytes().all(|b| b.is_ascii_digit()) {
                n_raw.parse::<i32>().ok()
            } else {
                None
            };
            let Some(n) = parsed.filter(|&v| v >= 1) else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.expectedN", &[]) }),
                );
                return Some(false);
            };
            pipe_client::send_shell_pong(n);
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/shell/settings-dirty" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let dirty = r.q("dirty", "");
            if dirty != "0" && dirty != "1" {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.expectedDirty0Or1", &[]) }),
                );
                return Some(false);
            }
            pipe_client::send_settings_dirty(dirty == "1");
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/shell/leave-settings" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let target = r.q("to", "");
            if !matches!(target.as_str(), "home" | "clips" | "setup" | "projector") {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.unknownView2", &[]) }),
                );
                return Some(false);
            }
            pipe_client::send_settings_leave(&target);
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/shell/nav" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let dir = r.q("dir", "");
            if dir != "back" && dir != "forward" {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.expectedDirBackOrForward", &[]) }),
                );
                return Some(false);
            }
            pipe_client::send_shell_nav(&dir);
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/power/playing" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let src = r.q("src", "");
            let st = r.q("state", "");
            if !power_src_re().is_match(&src) || (st != "1" && st != "0") {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.expectedSrcAndState1Or", &[]) }),
                );
                return Some(false);
            }
            let holding = playback_wake::report(&src, st == "1");
            response::send_json(r.stream, 200, &json!({ "ok": true, "holding": holding }));
            Some(false)
        }
        "/open-obs-settings" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            pipe_client::send_open_obs_settings();
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/quick-actions/state" => {
            let view = r.q("view", "");
            if r.method() == "POST" {
                let res = quick_actions::set(&view, r.body());
                let ok = res.get("ok").and_then(Value::as_bool) == Some(true);
                response::send_json(r.stream, if ok { 200 } else { 400 }, &res);
                return Some(false);
            }
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET or POST required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &json!({ "ok": true, "actions": quick_actions::get(&view) }));
            Some(false)
        }
        "/quick-actions/run" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let view = r.q("view", "");
            let id = r.q("id", "");
            let id_check = id.strip_prefix("page-").unwrap_or(&id);
            let sent = quick_actions::is_view(&view)
                && quick_actions::is_id(id_check)
                && pipe_client::send_quick_action(&view, &id);
            response::send_json(r.stream, if sent { 200 } else { 400 }, &json!({ "ok": sent }));
            Some(false)
        }
        "/obs-menu" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let Ok(idx) = r.q("index", "").parse::<i32>() else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.badMenu", &[]) }),
                );
                return Some(false);
            };
            if !(0..=15).contains(&idx) {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("helper.badMenu", &[]) }),
                );
                return Some(false);
            }
            pipe_client::send_obs_menu(idx);
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        _ => None,
    }
}

pub fn handle_notifications(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/notifications" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &notifications::get());
            Some(false)
        }
        "/notifications/read"
        | "/notifications/unread"
        | "/notifications/read-all"
        | "/notifications/dismiss"
        | "/notifications/clear" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let id = r.q("id", "");
            let res = if path == "/notifications/read-all" {
                notifications::mark_all_read()
            } else if path == "/notifications/clear" {
                notifications::clear()
            } else if id.trim().is_empty() {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("notifications.missingId", &[]) }),
                );
                return Some(false);
            } else if path == "/notifications/read" {
                notifications::mark_read(&id)
            } else if path == "/notifications/unread" {
                notifications::mark_unread(&id)
            } else {
                notifications::dismiss(&id)
            };
            response::send_json(r.stream, 200, &res);
            Some(false)
        }
        "/notifications/reader" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let id = r.q("id", "");
            if !notify_id_re().is_match(&id) {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("notifications.invalidId", &[]) }),
                );
                return Some(false);
            }
            let sent = pipe_client::send_notification_reader(&id);
            response::send_json(r.stream, if sent { 200 } else { 503 }, &json!({ "ok": sent }));
            Some(false)
        }
        "/notifications/reader/close" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            pipe_client::send_notification_reader_close();
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/done-popup/item" => {
            let item = done_popups::get(&r.q("id", ""));
            match item {
                Some(v) => response::send_json(r.stream, 200, &json!({ "ok": true, "item": v })),
                None => response::send_json(r.stream, 404, &json!({ "ok": false })),
            }
            Some(false)
        }
        "/done-popup/close" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            pipe_client::send_done_popup_close();
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/notifications/open-link" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let url = r.q("url", "");
            // scoped to GitHub release pages and the driver pages of the three GPU makers on purpose -- this is not a general "open any URL/file" primitive, only ever used for the link a notification itself carries
            let valid = !url.trim().is_empty()
                && !url.chars().any(|c| c.is_whitespace() || c.is_control())
                && url.len() >= 8
                && url[..8].eq_ignore_ascii_case("https://")
                && {
                    let rest = &url[8..];
                    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
                    if authority.is_empty() || authority.contains('@') {
                        false
                    } else {
                        let host = authority.split(':').next().unwrap_or("");
                        host.eq_ignore_ascii_case("github.com")
                            || crate::hooks::is_gpu_driver_page(&url)
                    }
                };
            if !valid {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("notifications.onlyAReleasePageOrA", &[]) }),
                );
                return Some(false);
            }
            if win32::shell_open(&url, None, None) {
                response::send_json(r.stream, 200, &json!({ "ok": true }));
            } else {
                response::send_json(
                    r.stream,
                    500,
                    &json!({ "ok": false, "message": locales::message("helper.failedToOpenNotificationLink", &[]) }),
                );
            }
            Some(false)
        }
        _ => None,
    }
}
