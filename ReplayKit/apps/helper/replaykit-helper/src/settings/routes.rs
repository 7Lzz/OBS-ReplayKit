// HTTP routes for settings, first-run setup, overlay preview/assets, and appearance/themes
use crate::clips::clip_buffer;
use crate::config;
use crate::http::{RouteRequest, response};
use crate::locales;
use crate::log;
use crate::obs_process;
use crate::pipe_client;
use crate::settings::{
    bongo_cat_files, desktop_color_picker, desktop_preview, hotkeys, http as settings_http,
    input_overlay_layouts, overlay_live, schema, search, themes,
};
use crate::shared_values::{WINDOW_LAYOUT_CLIPS_TITLE, WINDOW_LAYOUT_SETTINGS_TITLE};
use crate::state::constants;
use crate::update::{setup_exe, uninstall};
use crate::win32;
use regex::Regex;
use serde_json::{Value, json};
use std::fs;
use std::net::Shutdown;
use std::path::Path;
use std::sync::OnceLock;

pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    handle_settings_routes(r)
        .or_else(|| handle_setup_routes(r))
        .or_else(|| handle_overlay_routes(r))
        .or_else(|| handle_appearance_routes(r))
}

// reading and saving settings, hotkey capture, and settings search
pub fn handle_settings_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/settings/native" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            if r.req.query.contains_key("clip") {
                clip_buffer::report_disk_state(
                    r.q_flag("clip"),
                    r.q_flag("retained"),
                    &r.q("clipStamp", ""),
                );
            }
            match settings_http::get_native_settings_payload() {
                Ok(payload) => response::send_json(r.stream, 200, &payload),
                Err(msg) => response::send_json(r.stream, 500, &json!({ "ok": false, "message": msg })),
            }
            Some(false)
        }
        "/settings" => {
            if r.method() == "GET" {
                return match settings_http::get_settings_payload() {
                    Ok(payload) => Some(response::send_json_ka(r.stream, r.req, 200, &payload)),
                    Err(msg) => {
                        response::send_json(r.stream, 500, &json!({ "ok": false, "message": msg }));
                        Some(false)
                    }
                };
            }
            if r.method() == "POST" {
                match settings_http::save_settings_from_request(r.body()) {
                    Ok(result) => {
                        if result.get("restartRequired").and_then(Value::as_bool) == Some(true) {
                            let close = match obs_process::CloseRequest::begin() {
                                Ok(c) => c,
                                Err(err) => {
                                    response::send_json(
                                        r.stream,
                                        409,
                                        &json!({ "ok": false, "message": err }),
                                    );
                                    return Some(false);
                                }
                            };
                            response::send_json(r.stream, 200, &result);
                            let _ = r.stream.shutdown(Shutdown::Both);
                            close.run(&path, true, true);
                            return Some(false);
                        }
                        response::send_json(r.stream, 200, &result);
                        pipe_client::send_settings_applied();
                        crate::http::events::emit("settings");
                    }
                    Err(msg) => {
                        response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg }));
                    }
                }
                return Some(false);
            }
            response::send_plain(r.stream, 405, "GET or POST required");
            Some(false)
        }
        "/settings/hotkey-capture" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let active = r.q_flag("active");
            let owner = r.q("owner", "");
            let res = hotkeys::set_hotkey_capture(active, &owner);
            response::send_json(r.stream, 200, &res);
            Some(false)
        }
        "/settings/search" => {
            if r.method() == "POST" {
                search::set(&r.q("q", ""));
            } else if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET or POST required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &json!({ "ok": true, "q": search::get() }));
            Some(false)
        }
        _ => None,
    }
}

// first-run setup state, repair, and uninstall
pub fn handle_setup_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/setup/state" => {
            // fail-closed to not-pending so the dock never loops trying to open the wizard
            response::send_json(r.stream, 200, &schema::get_setup_state());
            Some(false)
        }
        "/setup/complete" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            match schema::set_setup_complete() {
                Ok(v) => response::send_json(r.stream, 200, &v),
                Err(msg) => response::send_json(r.stream, 500, &json!({ "ok": false, "message": msg })),
            }
            Some(false)
        }
        "/uninstall" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            match uninstall::start_cleanup_from_settings(r.body()) {
                Ok(v) => response::send_json(r.stream, 200, &v),
                Err(e) => response::send_json(r.stream, 400, &e.to_failure_json()),
            }
            Some(false)
        }
        "/setup/status" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &setup_exe::get_status());
            Some(false)
        }
        "/setup/repair" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            match setup_exe::repair() {
                Ok(v) => response::send_json(r.stream, 200, &v),
                Err(e) => response::send_json(r.stream, 400, &e.to_failure_json()),
            }
            Some(false)
        }
        _ => None,
    }
}

fn preview_asset_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/overlay-preview/([a-z0-9_-]+/[a-z0-9_-]+\.(png|json))$").unwrap())
}

// overlay preview, live position, Bongo Cat, and input overlay assets
pub fn handle_overlay_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/desktop-preview.jpg" => {
            match desktop_preview::get_desktop_preview_jpeg() {
                Some(jpeg) if !jpeg.is_empty() => {
                    let h = response::no_store_headers(&[("Content-Type", "image/jpeg")]);
                    response::send_bytes(r.stream, 200, "OK", &h, &jpeg);
                }
                _ => {
                    let h = response::no_store_headers(&[]);
                    response::send_bytes(r.stream, 503, "Service Unavailable", &h, &[]);
                }
            }
            return Some(false);
        }
        "/settings/overlay-preview" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            match overlay_live::overlay_preview_from_request(r.body()) {
                Ok(v) => response::send_json(r.stream, 200, &v),
                Err(msg) => response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg })),
            }
            return Some(false);
        }
        "/overlay/position" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &schema::get_overlay_position_live());
            return Some(false);
        }
        "/bongo-cat/manifest" => {
            response::send_json(r.stream, 200, &bongo_cat_files::manifest());
            return Some(false);
        }
        "/bongo-cat/picture" => {
            let rel = r.q("path", "");
            if let Some(picture) = bongo_cat_files::picture(&rel)
                && let Ok(bytes) = fs::read(&picture)
            {
                let h = response::no_store_headers(&[("Content-Type", "image/png")]);
                response::send_bytes(r.stream, 200, "OK", &h, &bytes);
            } else {
                response::send_json(r.stream, 404, &json!({ "ok": false }));
            }
            return Some(false);
        }
        "/input-overlay/file" => {
            let rel = r.q("path", "");
            if let Some(file) = input_overlay_layouts::served_file(&rel)
                && let Ok(bytes) = fs::read(&file)
            {
                let ctype = if file
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                {
                    "application/json"
                } else {
                    "image/png"
                };
                let h = response::no_store_headers(&[("Content-Type", ctype)]);
                response::send_bytes(r.stream, 200, "OK", &h, &bytes);
            } else {
                response::send_json(r.stream, 404, &json!({ "ok": false }));
            }
            return Some(false);
        }
        "/input-overlay/custom-sheet" => {
            if let Some(sheet) = input_overlay_layouts::custom_sheet()
                && let Ok(bytes) = fs::read(&sheet)
            {
                let h = response::no_store_headers(&[("Content-Type", "image/png")]);
                response::send_bytes(r.stream, 200, "OK", &h, &bytes);
            } else {
                response::send_json(r.stream, 500, &json!({ "ok": false }));
            }
            return Some(false);
        }
        "/input-overlay/custom" => {
            let raw_keys = r.q("keys", "");
            let keys: Vec<Value> = raw_keys
                .split(',')
                .filter(|k| !k.is_empty() && k.len() <= 8)
                .take(64)
                .map(|k| Value::String(k.to_string()))
                .collect();
            let layout = input_overlay_layouts::custom_layout(Some(&Value::Array(keys)));
            response::send_json(r.stream, 200, &layout);
            return Some(false);
        }
        _ => {}
    }

    if let Some(caps) = preview_asset_re().captures(&path) {
        let rel = &caps[1];
        let ext = &caps[2];
        let base_dir = config::get_dock_dir().join("overlay-preview");
        let full = base_dir.join(rel.replace('/', "\\"));
        let served = (|| -> Option<Vec<u8>> {
            let root = fs::canonicalize(&base_dir).ok()?;
            let canon = fs::canonicalize(&full).ok()?;
            let root_prefix = format!("{}\\", root.to_string_lossy().trim_end_matches('\\'));
            if canon
                .to_string_lossy()
                .to_ascii_lowercase()
                .starts_with(&root_prefix.to_ascii_lowercase())
                && canon.is_file()
            {
                fs::read(&canon).ok()
            } else {
                None
            }
        })();
        if let Some(bytes) = served {
            let ctype = if ext == "json" {
                "application/json"
            } else {
                "image/png"
            };
            let h = response::no_store_headers(&[("Content-Type", ctype)]);
            response::send_bytes(r.stream, 200, "OK", &h, &bytes);
        } else {
            response::send_json(r.stream, 404, &json!({ "ok": false }));
        }
        return Some(false);
    }

    None
}

fn user_icon_hash_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"-[0-9a-f]{8}$").unwrap())
}

pub fn user_icon_label(file_name: &str) -> String {
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    user_icon_hash_re().replace(stem, "").into_owned()
}

fn has_invalid_path_char(s: &str) -> bool {
    s.chars()
        .any(|c| (c as u32) < 0x20 || matches!(c, '"' | '<' | '>' | '|' | '?' | '*'))
}

// themes, app icons, desktop color picker, and window chrome styling
pub fn handle_appearance_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/style-window" => {
            let title = r.q("title", WINDOW_LAYOUT_CLIPS_TITLE);
            let taskbar = r.q_flag("taskbar");
            // the native plugin owns the icon (title bar + taskbar button) for its own Clips and ReplayKit Settings windows
            let plugin_owns_icon = title.eq_ignore_ascii_case(WINDOW_LAYOUT_CLIPS_TITLE)
                || title.eq_ignore_ascii_case(WINDOW_LAYOUT_SETTINGS_TITLE);
            // on the default app icon, leave the browser-hosted window's native icon alone
            let icon_path = if !plugin_owns_icon {
                schema::resolve_app_icon_path(&schema::normalize(&schema::read_settings()))
            } else {
                String::new()
            };
            let icon_opt = if icon_path.is_empty() {
                None
            } else {
                Some(Path::new(&icon_path))
            };
            let matched = win32::style_window(&title, icon_opt, taskbar);
            if matched <= 0 {
                log::write(&format!(
                    "/style-window title={title} : 0 matching OBS-family windows found"
                ));
            }
            response::send_json(r.stream, 200, &json!({ "ok": true, "matched": matched }));
            Some(false)
        }
        "/appearance/icons" => {
            let mut icons = vec![json!({
                "id": "default",
                "label": locales::message("settings.default", &[]),
                "url": "/obs-icon.svg?v=4",
            })];
            let app_dir = constants::app_icons_dir();
            if app_dir.is_dir()
                && let Ok(entries) = fs::read_dir(&app_dir)
            {
                let mut files: Vec<_> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_file())
                    .collect();
                files.sort_by(|a, b| {
                    a.to_string_lossy()
                        .to_ascii_lowercase()
                        .cmp(&b.to_string_lossy().to_ascii_lowercase())
                });
                for f in files {
                    let ext = f
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| format!(".{}", s.to_ascii_lowercase()))
                        .unwrap_or_default();
                    if !schema::APP_ICON_EXTS.contains(&ext.as_str()) {
                        continue;
                    }
                    let Some(name) = f.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if name.eq_ignore_ascii_case("replaykit.ico") {
                        continue;
                    }
                    let label = f.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
                    icons.push(json!({
                        "id": name,
                        "label": label,
                        "url": format!("/appearance/icon?file={}", urlencoding::encode(name)),
                    }));
                }
            }
            let user_dir = constants::user_icons_dir();
            if user_dir.is_dir()
                && let Ok(entries) = fs::read_dir(&user_dir)
            {
                let mut ufiles: Vec<_> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.extension()
                                .and_then(|s| s.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("ico"))
                    })
                    .collect();
                ufiles.sort_by(|a, b| {
                    a.to_string_lossy()
                        .to_ascii_lowercase()
                        .cmp(&b.to_string_lossy().to_ascii_lowercase())
                });
                for f in ufiles {
                    let Some(name) = f.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let id = format!("user/{name}");
                    icons.push(json!({
                        "id": id,
                        "label": user_icon_label(name),
                        "url": format!("/appearance/icon?file={}", urlencoding::encode(&id)),
                        "deletable": true,
                    }));
                }
            }
            let s = schema::normalize(&schema::read_settings());
            response::send_json(
                r.stream,
                200,
                &json!({
                    "ok": true,
                    "icons": Value::Array(icons),
                    "selected": s.get("appIcon").and_then(Value::as_str).unwrap_or("default"),
                    "customPath": s.get("appIconCustomPath").and_then(Value::as_str).unwrap_or(""),
                }),
            );
            Some(false)
        }
        "/appearance/icon" => {
            let raw = r.q("file", "");
            if has_invalid_path_char(&raw) {
                response::send_json(r.stream, 404, &json!({ "ok": false }));
                return Some(false);
            }
            let is_user = raw.starts_with("user/");
            let file = Path::new(&raw)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let ext = Path::new(file)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{}", s.to_ascii_lowercase()))
                .unwrap_or_default();
            let dir = if is_user {
                constants::user_icons_dir()
            } else {
                constants::app_icons_dir()
            };
            if !file.is_empty() && schema::APP_ICON_EXTS.contains(&ext.as_str()) {
                let full = dir.join(file);
                if full.is_file() {
                    match fs::read(&full) {
                        Ok(bytes) => {
                            let ctype = match ext.as_str() {
                                ".ico" => "image/x-icon",
                                ".png" => "image/png",
                                ".bmp" => "image/bmp",
                                _ => "image/jpeg",
                            };
                            let h = response::no_store_headers(&[("Content-Type", ctype)]);
                            response::send_bytes(r.stream, 200, "OK", &h, &bytes);
                            return Some(false);
                        }
                        Err(e) => log::write(&format!("/appearance/icon read: {e}")),
                    }
                }
            }
            response::send_json(r.stream, 404, &json!({ "ok": false }));
            Some(false)
        }
        "/appearance/delete-icon" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let raw = r.q("file", "");
            if !raw.starts_with("user/") || has_invalid_path_char(&raw) {
                response::send_json(
                    r.stream,
                    400,
                    &json!({
                        "ok": false,
                        "message": locales::message("settings.onlySavedCustomIconsCanBe", &[]),
                    }),
                );
                return Some(false);
            }
            let file = Path::new(&raw)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let ext = Path::new(file)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{}", s.to_ascii_lowercase()))
                .unwrap_or_default();
            if file.is_empty() || !schema::APP_ICON_EXTS.contains(&ext.as_str()) {
                response::send_json(
                    r.stream,
                    400,
                    &json!({
                        "ok": false,
                        "message": locales::message("settings.onlySavedCustomIconsCanBe", &[]),
                    }),
                );
                return Some(false);
            }
            let user_dir = constants::user_icons_dir();
            let full = user_dir.join(file);
            if replaykit_shared::win32_common::is_reparse_point(&user_dir)
                || replaykit_shared::win32_common::is_reparse_point(&full)
            {
                response::send_json(
                    r.stream,
                    400,
                    &json!({
                        "ok": false,
                        "message": locales::message("settings.onlySavedCustomIconsCanBe", &[]),
                    }),
                );
                return Some(false);
            }
            let s = schema::normalize(&schema::read_settings());
            let mut selected = s
                .get("appIcon")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let was_selected = selected == format!("user/{file}");
            if !file.is_empty() && full.is_file()
                && let Err(e) = fs::remove_file(&full)
            {
                log::write(&format!("/appearance/delete-icon: {e}"));
                response::send_json(
                    r.stream,
                    500,
                    &json!({ "ok": false, "message": e.to_string() }),
                );
                return Some(false);
            }
            if was_selected {
                let _ = schema::set_app_icon_and_apply("default");
                selected = "default".into();
            }
            response::send_json(
                r.stream,
                200,
                &json!({ "ok": true, "wasSelected": was_selected, "selected": selected }),
            );
            Some(false)
        }
        "/appearance/themes" => {
            let s = schema::normalize(&schema::read_settings());
            let mut list: Vec<Value> = Vec::new();
            for &(k, v) in themes::PRESET_ORDER {
                let tk = themes::resolve(&json!({ "theme": k }));
                list.push(json!({
                    "id": k,
                    "label": themes::shown_preset_label(k, v),
                    "swatch": themes::theme_swatch(&tk),
                    "seed": tk.to_seed_json(),
                }));
            }
            let user_dir = constants::user_themes_dir();
            if user_dir.is_dir()
                && let Ok(entries) = fs::read_dir(&user_dir)
            {
                let mut files: Vec<_> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.extension()
                                .and_then(|s| s.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                    })
                    .collect();
                files.sort_by(|a, b| {
                    a.to_string_lossy()
                        .to_ascii_lowercase()
                        .cmp(&b.to_string_lossy().to_ascii_lowercase())
                });
                for f in files {
                    let Some(stem) = f.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let Some(fname) = f.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let id = format!("user/{stem}");
                    let tk = themes::resolve(&json!({ "theme": id }));
                    list.push(json!({
                        "id": id,
                        "label": themes::user_theme_label(fname),
                        "swatch": themes::theme_swatch(&tk),
                        "seed": tk.to_seed_json(),
                        "deletable": true,
                    }));
                }
            }
            response::send_json(
                r.stream,
                200,
                &json!({
                    "ok": true,
                    "themes": Value::Array(list),
                    "selected": s.get("theme").and_then(Value::as_str).unwrap_or("default"),
                    "custom": s["themeCustom"],
                }),
            );
            Some(false)
        }
        "/rk-theme.css" => {
            let s = schema::normalize(&schema::read_settings());
            let css = if s.get("theme").and_then(Value::as_str).unwrap_or("default") == "default" {
                "/* default theme */".to_string()
            } else {
                themes::dock_css(&themes::resolve(&s))
            };
            let h = response::no_store_headers(&[("Content-Type", "text/css; charset=utf-8")]);
            response::send_bytes(r.stream, 200, "OK", &h, css.as_bytes());
            Some(false)
        }
        "/appearance/theme.css" => {
            let mut s = schema::normalize(&schema::read_settings());
            let preview_id = r.q("theme", "");
            if !preview_id.is_empty()
                && let Some(obj) = s.as_object_mut()
            {
                obj.insert("theme".into(), Value::String(preview_id));
            }
            let raw_custom = r.q("custom", "");
            if !raw_custom.is_empty() {
                match serde_json::from_str::<Value>(&raw_custom) {
                    Ok(custom) if custom.is_object() => {
                        if let Some(obj) = s.as_object_mut() {
                            obj.insert("themeCustom".into(), custom);
                            obj.insert("theme".into(), Value::String("custom".into()));
                        }
                    }
                    _ => {
                        response::send_plain(r.stream, 400, "custom must be a json object");
                        return Some(false);
                    }
                }
            }
            let css = if s.get("theme").and_then(Value::as_str).unwrap_or("default") == "default" {
                themes::dock_css(&themes::resolve(&json!({ "theme": "default" })))
            } else {
                themes::dock_css(&themes::resolve(&s))
            };
            let h = response::no_store_headers(&[("Content-Type", "text/css; charset=utf-8")]);
            response::send_bytes(r.stream, 200, "OK", &h, css.as_bytes());
            Some(false)
        }
        "/appearance/theme-preview" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let mut s = schema::normalize(&schema::read_settings());
            let body = r.body().trim();
            if !body.is_empty() {
                match serde_json::from_str::<Value>(body) {
                    Ok(Value::Object(map)) => {
                        if let Some(theme_id) = map.get("theme").and_then(Value::as_str)
                            && !theme_id.is_empty()
                            && let Some(obj) = s.as_object_mut()
                        {
                            obj.insert("theme".into(), Value::String(theme_id.to_string()));
                        }
                        if let Some(custom) = map.get("custom").filter(|v| v.is_object())
                            && let Some(obj) = s.as_object_mut()
                        {
                            obj.insert("themeCustom".into(), custom.clone());
                            obj.insert("theme".into(), Value::String("custom".into()));
                        }
                    }
                    _ => {
                        response::send_plain(r.stream, 400, "body must be a json object");
                        return Some(false);
                    }
                }
            }
            settings_http::set_theme_preview(&s);
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            Some(false)
        }
        "/appearance/save-theme" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let label = r.q("label", "");
            let existing_id = r.q("id", "");
            let payload = if r.body().trim().is_empty() {
                None
            } else {
                serde_json::from_str::<Value>(r.body())
                    .ok()
                    .filter(Value::is_object)
            };
            let Some(payload) = payload else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({
                        "ok": false,
                        "message": locales::message("settings.missingThemeColours", &[]),
                    }),
                );
                return Some(false);
            };
            match themes::save_user_theme(&label, &payload, &existing_id) {
                Some(id) => response::send_json(r.stream, 200, &json!({ "ok": true, "id": id })),
                None => {
                    let msg = if existing_id.is_empty() {
                        locales::message("settings.couldNotSaveTheme", &[])
                    } else {
                        locales::message("settings.savedThemeNoLongerExists", &[])
                    };
                    response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg }));
                }
            }
            Some(false)
        }
        "/appearance/pick-color" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            match desktop_color_picker::pick() {
                Ok(color) => {
                    response::send_json(
                        r.stream,
                        200,
                        &json!({ "ok": true, "cancelled": color.is_empty(), "color": color }),
                    );
                }
                Err(err) => {
                    log::write(&format!("/appearance/pick-color: {err}"));
                    response::send_json(
                        r.stream,
                        500,
                        &json!({
                            "ok": false,
                            "message": locales::message(
                                "settings.desktopColorPickerFailedError",
                                &[("error", err)],
                            ),
                        }),
                    );
                }
            }
            Some(false)
        }
        "/appearance/delete-theme" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let raw = r.q("id", "");
            if !raw.starts_with("user/") {
                response::send_json(
                    r.stream,
                    400,
                    &json!({
                        "ok": false,
                        "message": locales::message("settings.onlySavedThemesCanBeRemoved", &[]),
                    }),
                );
                return Some(false);
            }
            let name = Path::new(&raw[5..])
                .file_name()
                .and_then(|s| Path::new(s).file_stem())
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let s = schema::normalize(&schema::read_settings());
            let selected = s
                .get("theme")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let was_selected = selected == format!("user/{name}");
            let full = constants::user_themes_dir().join(format!("{name}.json"));
            if !name.is_empty()
                && full.is_file()
                && let Err(e) = fs::remove_file(&full)
            {
                log::write(&format!("/appearance/delete-theme: {e}"));
                response::send_json(
                    r.stream,
                    500,
                    &json!({ "ok": false, "message": e.to_string() }),
                );
                return Some(false);
            }
            if was_selected {
                let restart = schema::set_theme_and_apply("default");
                response::send_json(
                    r.stream,
                    200,
                    &json!({
                        "ok": true,
                        "wasSelected": true,
                        "selected": "default",
                        "restartRequired": restart,
                    }),
                );
                return Some(false);
            }
            response::send_json(
                r.stream,
                200,
                &json!({ "ok": true, "wasSelected": false, "selected": selected }),
            );
            Some(false)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_user_icon_hash_suffix() {
        assert_eq!(user_icon_label("40-a1b2c3d4.ico"), "40");
        assert_eq!(user_icon_label("my-icon-deadbeef.ico"), "my-icon");
        assert_eq!(user_icon_label("plain.ico"), "plain");
    }

    #[test]
    fn preview_asset_regex_blocks_traversal() {
        assert!(preview_asset_re().is_match("/overlay-preview/bongo-models/cat_01.json"));
        assert!(preview_asset_re().is_match("/overlay-preview/bongo-keys/key_a.png"));
        assert!(!preview_asset_re().is_match("/overlay-preview/../secret.json"));
        assert!(!preview_asset_re().is_match("/overlay-preview/a/b/c.png"));
        assert!(!preview_asset_re().is_match("/overlay-preview/bongo-keys/key.svg"));
    }
}
