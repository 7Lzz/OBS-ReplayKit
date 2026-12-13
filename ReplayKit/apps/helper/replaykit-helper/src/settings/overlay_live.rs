// live OBS overlay and capture operations: opacity filter, capture cursor, game window enumeration,
// screenshare capture mode switching, scene file rewrite, and live overlay preview
use crate::config;
use crate::locales;
use crate::log;
use crate::obs_request;
use crate::settings::{recording, scene_json, schema, store};
use crate::shared::overlay_scene;
use crate::shared_values::*;
use crate::state::constants;
use crate::win32;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetShellWindow, GetWindowLongW,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, WS_CHILD,
    WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

pub fn get_overlay_opacity_live_filter_info(filters: Option<&[Value]>) -> Value {
    if let Some(arr) = filters {
        for filter in arr {
            let name = filter.get("filterName").and_then(Value::as_str).unwrap_or("");
            if name == OVERLAY_SCENE_OPACITY_FILTER_NAME {
                return json!({
                    "found": true,
                    "name": name,
                    "kind": filter.get("filterKind").and_then(Value::as_str).unwrap_or(""),
                    "settings": filter.get("filterSettings").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})),
                    "enabled": filter.get("filterEnabled").and_then(Value::as_bool).unwrap_or(true),
                    "managed": true,
                });
            }
        }
    }
    json!({
        "found": false,
        "name": "",
        "kind": "",
        "settings": {},
        "enabled": false,
        "managed": false,
    })
}

pub fn get_overlay_opacity_percent_from_filter_settings(
    filter_settings: Option<&Map<String, Value>>,
) -> Option<i32> {
    let val = filter_settings?.get("opacity")?.as_f64()?;
    if !val.is_finite() {
        return None;
    }
    if val > 1.0 {
        Some(val.min(100.0).round_ties_even() as i32)
    } else {
        Some((val.max(0.0) * 100.0).round_ties_even() as i32)
    }
}

pub fn get_source_filter_list_live(source_name: &str) -> Value {
    let list = obs_request::invoke(
        "GetSourceFilterList",
        Some(&json!({ "sourceName": source_name })),
        3000,
    );
    if !list.ok {
        return json!({ "ok": false, "message": list.message, "filters": [] });
    }
    let filters = list
        .data
        .as_ref()
        .and_then(|d| d.get("filters").or_else(|| d.get("sourceFilters")))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({ "ok": true, "message": "", "filters": Value::Array(filters) })
}

pub fn test_source_exists_for_filters(source_name: &str) -> bool {
    get_source_filter_list_live(source_name)
        .get("ok")
        .and_then(Value::as_bool)
        == Some(true)
}

fn get_latest_scene_collection_path() -> Option<PathBuf> {
    let root = constants::obs_scenes_dir();
    let entries = fs::read_dir(&root).ok()?;
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
        .max_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
}

pub fn get_scene_file_overlay_opacity_percent(settings: &Value) -> Value {
    let miss = json!({ "ok": false, "opacity": Value::Null, "sourceName": "", "filterName": "" });
    let Some(path) = get_latest_scene_collection_path() else {
        return miss;
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return miss;
    };
    let Ok(data) = serde_json::from_str::<Value>(text.strip_prefix('\u{FEFF}').unwrap_or(&text)) else {
        return miss;
    };
    let Some(sources) = data.get("sources").and_then(Value::as_array) else {
        return miss;
    };
    let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");
    for name in get_overlay_candidate_source_names(style) {
        for src in sources {
            if src.get("name").and_then(Value::as_str) != Some(name.as_str()) {
                continue;
            }
            if let Some(filters) = src.get("filters").and_then(Value::as_array) {
                for f in filters {
                    if let Some(fobj) = f.as_object()
                        && scene_json::is_managed_overlay_opacity_json(fobj, "")
                        && let Some(op) = get_overlay_opacity_percent_from_filter_settings(
                            fobj.get("settings").and_then(Value::as_object),
                        )
                    {
                        return json!({
                            "ok": true,
                            "opacity": op,
                            "sourceName": name,
                            "filterName": fobj.get("name").and_then(Value::as_str).unwrap_or(""),
                        });
                    }
                }
            }
        }
    }
    miss
}

pub fn apply_overlay_opacity_live(
    source_name: &str,
    opacity_percent: i32,
    settings: Option<&Value>,
) -> Value {
    let list = get_source_filter_list_live(source_name);
    if list.get("ok").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": false, "message": list["message"] });
    }
    let existing = get_overlay_opacity_live_filter_info(
        list.get("filters").and_then(Value::as_array).map(Vec::as_slice),
    );
    let found = existing.get("found").and_then(Value::as_bool) == Some(true);
    let mut existing_name = if found {
        existing.get("name").and_then(Value::as_str).unwrap_or("").to_string()
    } else {
        String::new()
    };
    let has_color = scene_json::has_overlay_color_adjustments(settings);
    let mut legacy = if found {
        scene_json::overlay_opacity_filter_uses_legacy_percent(
            existing.get("kind").and_then(Value::as_str).unwrap_or(""),
            existing.get("settings").and_then(Value::as_object),
        )
    } else {
        false
    };

    if opacity_percent >= LIMIT_OVERLAY_OPACITY_MAX && !has_color {
        if existing_name.is_empty() {
            return json!({ "ok": true, "message": "" });
        }
        let set_full = obs_request::invoke(
            "SetSourceFilterSettings",
            Some(&json!({
                "sourceName": source_name,
                "filterName": existing_name,
                "filterSettings": scene_json::overlay_opacity_filter_settings_live(LIMIT_OVERLAY_OPACITY_MAX, legacy, settings),
                "overlay": true,
            })),
            3000,
        );
        if !set_full.ok {
            return json!({ "ok": false, "message": set_full.message });
        }
        let en = obs_request::invoke(
            "SetSourceFilterEnabled",
            Some(&json!({ "sourceName": source_name, "filterName": existing_name, "filterEnabled": true })),
            3000,
        );
        return if en.ok {
            json!({ "ok": true, "message": "" })
        } else {
            json!({ "ok": false, "message": en.message })
        };
    }

    let filter_settings = scene_json::overlay_opacity_filter_settings_live(opacity_percent, legacy, settings);
    if !existing_name.is_empty() {
        let set = obs_request::invoke(
            "SetSourceFilterSettings",
            Some(&json!({
                "sourceName": source_name,
                "filterName": existing_name,
                "filterSettings": filter_settings,
                "overlay": true,
            })),
            3000,
        );
        if !set.ok {
            return json!({ "ok": false, "message": set.message });
        }
    } else {
        let create = obs_request::invoke(
            "CreateSourceFilter",
            Some(&json!({
                "sourceName": source_name,
                "filterName": OVERLAY_SCENE_OPACITY_FILTER_NAME,
                "filterKind": OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND,
                "filterSettings": filter_settings,
            })),
            3000,
        );
        if !create.ok {
            let fb = obs_request::invoke(
                "CreateSourceFilter",
                Some(&json!({
                    "sourceName": source_name,
                    "filterName": OVERLAY_SCENE_OPACITY_FILTER_NAME,
                    "filterKind": OVERLAY_SCENE_OPACITY_FILTER_KIND,
                    "filterSettings": scene_json::overlay_opacity_filter_settings_live(opacity_percent, true, settings),
                })),
                3000,
            );
            if !fb.ok {
                return json!({ "ok": false, "message": create.message });
            }
        }
        existing_name = OVERLAY_SCENE_OPACITY_FILTER_NAME.to_string();
        let created_list = get_source_filter_list_live(source_name);
        if created_list.get("ok").and_then(Value::as_bool) == Some(true) {
            let cf = get_overlay_opacity_live_filter_info(
                created_list.get("filters").and_then(Value::as_array).map(Vec::as_slice),
            );
            if cf.get("found").and_then(Value::as_bool) == Some(true) {
                legacy = scene_json::overlay_opacity_filter_uses_legacy_percent(
                    cf.get("kind").and_then(Value::as_str).unwrap_or(""),
                    cf.get("settings").and_then(Value::as_object),
                );
                if legacy {
                    let sc = obs_request::invoke(
                        "SetSourceFilterSettings",
                        Some(&json!({
                            "sourceName": source_name,
                            "filterName": existing_name,
                            "filterSettings": scene_json::overlay_opacity_filter_settings_live(opacity_percent, true, settings),
                            "overlay": true,
                        })),
                        3000,
                    );
                    if !sc.ok {
                        return json!({ "ok": false, "message": sc.message });
                    }
                }
            }
        }
    }
    let en = obs_request::invoke(
        "SetSourceFilterEnabled",
        Some(&json!({ "sourceName": source_name, "filterName": existing_name, "filterEnabled": true })),
        3000,
    );
    if en.ok {
        json!({ "ok": true, "message": "" })
    } else {
        json!({ "ok": false, "message": en.message })
    }
}

pub fn set_capture_cursor_source_json(source: &mut Map<String, Value>, settings: &Value) {
    let name = source.get("name").and_then(Value::as_str).unwrap_or("");
    let id = source.get("id").and_then(Value::as_str).unwrap_or("");
    let key = if name == OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME
        || id == OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_KIND
    {
        "showCursorDisplayCapture"
    } else if name == OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME
        || id == OVERLAY_SCENE_GAME_CAPTURE_SOURCE_KIND
    {
        "showCursorGameCapture"
    } else {
        return;
    };
    let mut ss = source
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    ss.insert("capture_cursor".into(), json!(scene_json::cursor_setting(settings, key)));
    source.insert("settings".into(), Value::Object(ss));
}

pub fn apply_cursor_live(settings: &Value) -> Value {
    let mut applied: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for (src, prop, key) in [
        (OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME, "capture_cursor", "showCursorDisplayCapture"),
        (OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME, "capture_cursor", "showCursorGameCapture"),
        (OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME, "cursor", "showCursorWindowCapture"),
    ] {
        let set = obs_request::invoke(
            "SetInputSettings",
            Some(&json!({
                "inputName": src,
                "inputSettings": { prop: scene_json::cursor_setting(settings, key) },
                "overlay": true,
            })),
            3000,
        );
        if set.ok {
            if !applied.iter().any(|s| s == "Mouse cursor") {
                applied.push("Mouse cursor".into());
            }
        } else if set.unavailable {
            warnings.push(locales::message("settings.mouseCursorWasSavedButObs", &[("error", set.message)]));
            break;
        } else if set.code != 600 {
            warnings.push(locales::message(
                "settings.mouseCursorWasSavedButThe",
                &[("target", src.to_string()), ("error", set.message)],
            ));
        }
    }
    json!({ "applied": applied, "warnings": warnings })
}

pub fn set_display_capture_cursor_live(settings: &Value) -> Value {
    let wanted = json!({ "capture_cursor": scene_json::cursor_setting(settings, "showCursorDisplayCapture") });
    match set_input_settings_if_changed(OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME, &wanted) {
        Ok(()) => json!({ "ok": true, "message": "" }),
        Err(message) => json!({ "ok": false, "message": message }),
    }
}

// native Win32 visible top-level window enumeration for the Auto Game List picker
fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0i32;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<i32>() as u32,
        )
        .is_ok()
    };
    ok && cloaked != 0
}

fn get_window_title_trimmed(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let cap = (len as usize).min(512) + 1;
    let mut buf = vec![0u16; cap];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    win32::from_wide_null(&buf[..n as usize]).trim().to_string()
}

fn get_window_class_trimmed(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    win32::from_wide_null(&buf[..n as usize]).trim().to_string()
}

struct EnumCtx {
    shell_window: HWND,
    candidates: Vec<Value>,
    seen: HashSet<String>,
    proc_cache: HashMap<u32, String>,
}

unsafe extern "system" fn enum_game_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
    if hwnd == ctx.shell_window {
        return BOOL(1);
    }
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }
    if is_window_cloaked(hwnd) {
        return BOOL(1);
    }
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (style & WS_CHILD.0) != 0 || (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return BOOL(1);
    }
    let mut title = get_window_title_trimmed(hwnd);
    if title.is_empty() {
        return BOOL(1);
    }
    let mut class_name = get_window_class_trimmed(hwnd);
    if class_name.is_empty() {
        return BOOL(1);
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return BOOL(1);
    }
    let mut exe = ctx
        .proc_cache
        .entry(pid)
        .or_insert_with(|| {
            win32::process_name_for_pid(pid)
                .map(|mut n| {
                    if !n.to_ascii_lowercase().ends_with(".exe") {
                        n.push_str(".exe");
                    }
                    n
                })
                .unwrap_or_default()
        })
        .clone();
    if exe.is_empty() || schema::test_blocked_game_window_exe(&exe) {
        return BOOL(1);
    }
    if title.chars().count() > schema::GAME_WINDOW_TITLE_MAX {
        title = title.chars().take(schema::GAME_WINDOW_TITLE_MAX).collect();
    }
    if class_name.chars().count() > schema::GAME_WINDOW_CLASS_MAX {
        class_name = class_name.chars().take(schema::GAME_WINDOW_CLASS_MAX).collect();
    }
    if exe.chars().count() > schema::GAME_WINDOW_EXE_MAX {
        exe = exe.chars().take(schema::GAME_WINDOW_EXE_MAX).collect();
    }
    let token = schema::new_obs_window_token(&title, &class_name, &exe);
    if !ctx.seen.insert(token.clone()) {
        return BOOL(1);
    }
    ctx.candidates.push(json!({
        "value": token,
        "token": token,
        "label": format!("[{exe}]: {title}"),
        "title": title,
        "className": class_name,
        "exeName": exe,
    }));
    BOOL(if ctx.candidates.len() < 80 { 1 } else { 0 })
}

pub fn get_game_window_candidates(saved_window: &str) -> Vec<Value> {
    let mut ctx = EnumCtx {
        shell_window: unsafe { GetShellWindow() },
        candidates: Vec::new(),
        seen: HashSet::new(),
        proc_cache: HashMap::new(),
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_game_window_cb),
            LPARAM(&mut ctx as *mut EnumCtx as isize),
        );
    }
    ctx.candidates.sort_by(|a, b| {
        let la = a.get("label").and_then(Value::as_str).unwrap_or("");
        let lb = b.get("label").and_then(Value::as_str).unwrap_or("");
        la.to_ascii_lowercase().cmp(&lb.to_ascii_lowercase())
    });
    if !saved_window.trim().is_empty() {
        let has_saved = ctx
            .candidates
            .iter()
            .any(|c| c.get("value").and_then(Value::as_str) == Some(saved_window));
        if !has_saved {
            let entry = match schema::convert_from_obs_window_token(saved_window) {
                Ok(Some(saved)) => json!({
                    "value": saved["token"],
                    "token": saved["token"],
                    "label": saved["label"],
                    "blurb": locales::message("settings.savedSelection", &[]),
                    "title": saved["title"],
                    "className": saved["className"],
                    "exeName": saved["exeName"],
                    "saved": true,
                }),
                _ => json!({
                    "value": saved_window,
                    "label": schema::get_window_label_from_token(saved_window),
                    "blurb": locales::message("settings.savedSelection", &[]),
                    "saved": true,
                }),
            };
            ctx.candidates.insert(0, entry);
        }
    }
    ctx.candidates
}

// obs restarts a capture on every settings update, even one that changes nothing, and the restart shows as black frames in the recording and the stream, so settings that are already there are not sent again
fn set_input_settings_if_changed(input_name: &str, wanted: &Value) -> Result<(), String> {
    let current = obs_request::invoke("GetInputSettings", Some(&json!({ "inputName": input_name })), 3000);
    let have = current.data.as_ref().and_then(|d| d.get("inputSettings")).and_then(Value::as_object);
    let same = match (have, wanted.as_object()) {
        (Some(have), Some(wanted)) => current.ok && wanted.iter().all(|(k, v)| have.get(k) == Some(v)),
        _ => false,
    };
    if same {
        return Ok(());
    }
    let set = obs_request::invoke(
        "SetInputSettings",
        Some(&json!({ "inputName": input_name, "inputSettings": wanted, "overlay": true })),
        3000,
    );
    if set.ok { Ok(()) } else { Err(set.message) }
}

pub fn apply_screenshare_capture_live(settings: &Value, preset: Option<&Value>) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    let mut applied: Vec<String> = Vec::new();
    let mode = settings
        .get("screenshareCaptureMode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let use_desktop = mode == "desktop" || mode == "hybrid_auto";
    let use_game = mode == "game_auto";
    let use_window = mode == "game_window";

    let scene = schema::get_scene_name();
    if scene.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = scene.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "applied": applied,
            "warnings": [locales::message("settings.screenshareSceneLookupFailedError", &[("error", err)])],
        });
    }
    let scene_name = scene.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let items_res = schema::get_scene_items(&scene_name);
    if items_res.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = items_res.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "applied": applied,
            "warnings": [locales::message("settings.screenshareSceneItemsFailedError", &[("error", err)])],
        });
    }
    let mut items = items_res
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let game_settings = scene_json::get_game_capture_input_settings(settings);
    let disp_ens = schema::ensure_input_scene_item(
        &scene_name,
        OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
        OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_KIND,
        &schema::display_capture_method_settings(),
        use_desktop,
    );
    if disp_ens.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = disp_ens.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message("settings.couldNotPrepareDisplayCaptureError", &[("error", err)]));
    }
    let display = if disp_ens.get("ok").and_then(Value::as_bool) == Some(true) {
        disp_ens.get("item").cloned()
    } else {
        schema::find_scene_item(Some(&items), OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME)
    };

    let game_ens = schema::ensure_input_scene_item(
        &scene_name,
        OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME,
        OVERLAY_SCENE_GAME_CAPTURE_SOURCE_KIND,
        &game_settings,
        use_game,
    );
    if game_ens.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = game_ens.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message("settings.couldNotPrepareGameCaptureError", &[("error", err)]));
    }
    let game = if game_ens.get("ok").and_then(Value::as_bool) == Some(true) {
        game_ens.get("item").cloned()
    } else {
        schema::find_scene_item(Some(&items), OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME)
    };

    let mut window_settings = scene_json::get_window_capture_input_settings(settings);
    if mode == "hybrid_auto"
        && let Some(obj) = window_settings.as_object_mut()
    {
        obj.remove("window");
    }
    let win_ens = schema::ensure_input_scene_item(
        &scene_name,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND,
        &window_settings,
        use_window,
    );
    if win_ens.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = win_ens.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message("settings.couldNotPrepareWindowCaptureError", &[("error", err)]));
    }
    let refreshed = schema::get_scene_items(&scene_name);
    if refreshed.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(arr) = refreshed.get("items").and_then(Value::as_array)
    {
        items = arr.clone();
    }
    let window = schema::find_scene_item(Some(&items), OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME);

    if !use_desktop {
        let hide = schema::set_scene_item_enabled(&scene_name, display.as_ref(), false);
        if hide.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = hide.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message("settings.couldNotHideDisplayCaptureError", &[("error", err)]));
        }
    }

    let cursor_res = set_display_capture_cursor_live(settings);
    if cursor_res.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = cursor_res.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message("settings.couldNotUpdateTheDisplayCapture", &[("error", err)]));
    }

    if let Err(message) = set_input_settings_if_changed(OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME, &game_settings) {
        warnings.push(locales::message("settings.couldNotUpdateGameCaptureSettings", &[("error", message)]));
    }
    if let Err(message) = set_input_settings_if_changed(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME, &window_settings) {
        warnings.push(locales::message("settings.couldNotUpdateWindowCaptureSettings", &[("error", message)]));
    }

    if use_window
        && settings
            .get("screenshareGameWindow")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .is_empty()
    {
        warnings.push(locales::message("settings.specificGameCaptureWasSelectedWithout", &[]));
    }

    let eg = schema::set_scene_item_enabled(&scene_name, game.as_ref(), use_game);
    if eg.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = eg.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message("settings.couldNotToggleGameCaptureError", &[("error", err)]));
    }
    let ew = schema::set_scene_item_enabled(&scene_name, window.as_ref(), use_window);
    if ew.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = ew.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message("settings.couldNotToggleWindowCaptureError", &[("error", err)]));
    }
    if use_desktop {
        let ed = schema::set_scene_item_enabled(&scene_name, display.as_ref(), true);
        if ed.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = ed.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message("settings.couldNotShowDisplayCaptureError", &[("error", err)]));
        }
    }

    let order = schema::set_window_capture_scene_order(&scene_name, Some(&items));
    if order.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = order.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message("settings.couldNotPositionWindowCaptureUnder", &[("error", err)]));
    }

    if let Some(p) = preset {
        for capture_name in [
            OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
            OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
            OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME,
        ] {
            let cap = schema::find_scene_item(Some(&items), capture_name);
            let ct = scene_json::main_capture_transform(capture_name, p);
            let cr = schema::set_scene_item_transform(&scene_name, cap.as_ref(), &ct);
            if cr.get("ok").and_then(Value::as_bool) != Some(true) {
                let err = cr.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                warnings.push(locales::message(
                    "settings.couldNotFitCapturenameToCanvas",
                    &[("captureName", capture_name.to_string()), ("error", err)],
                ));
            }
        }
    }

    if use_desktop {
        applied.push("desktop capture source".into());
    } else if use_window {
        applied.push("window capture source".into());
    } else {
        applied.push("game capture source".into());
    }
    json!({ "ok": warnings.is_empty(), "applied": applied, "warnings": warnings })
}

// full read-modify-write of the live scene collection JSON file (+ pending staged copy)
pub fn set_overlay_scene_file(settings: &Value, preset: &Value) -> Value {
    let run = (|| -> Result<String, String> {
        let path = scene_json::get_scene_collection_path()?;
        if !path.is_file() {
            return Err(locales::message("settings.obsSceneCollectionFileWasNot", &[]));
        }
        let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let mut data: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
            .map_err(|e| e.to_string())?;
        let Some(root_obj) = data.as_object_mut() else {
            return Err(locales::message("settings.obsSceneCollectionHasNoSources", &[]));
        };
        let mut sources = root_obj
            .remove("sources")
            .and_then(|v| match v {
                Value::Array(a) => Some(a),
                _ => None,
            })
            .ok_or_else(|| locales::message("settings.obsSceneCollectionHasNoSources", &[]))?;
        let mut groups = root_obj
            .remove("groups")
            .and_then(|v| match v {
                Value::Array(a) => Some(a),
                _ => None,
            })
            .unwrap_or_default();

        recording::remove_bongo_standby(&mut sources, &mut groups);

        let overlay_style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");
        let use_input_overlay = overlay_style == "input_overlay";
        let use_bongo = overlay_style == "bongo_cat";
        let use_motion_blur = settings
            .get("motionBlurEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mb_strength = scene_json::motion_blur_strength(settings);
        let input_source_names = [OVERLAY_SCENE_WASD_SOURCE_NAME, OVERLAY_SCENE_MOUSE_SOURCE_NAME];

        let mut input_group_idx = groups.iter().position(|g| {
            g.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME)
        });
        let input_group_uuid = input_group_idx
            .and_then(|i| groups[i].get("uuid").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        let mut existing_input_uuids: HashSet<String> = HashSet::new();
        for src in &sources {
            let name = src.get("name").and_then(Value::as_str).unwrap_or("");
            if input_source_names.contains(&name)
                && let Some(u) = src.get("uuid").and_then(Value::as_str)
                && !u.trim().is_empty()
            {
                existing_input_uuids.insert(u.to_string());
            }
        }

        let bongo_idx = sources
            .iter()
            .position(|s| s.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_BONGO_SOURCE_NAME))
            .or_else(|| {
                sources.iter().position(|s| {
                    scene_json::is_bongo_input_kind(s.get("id").and_then(Value::as_str).unwrap_or(""))
                })
            });
        let mut bongo_uuid = bongo_idx
            .and_then(|i| sources[i].get("uuid").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();

        let wc_idx = sources.iter().position(|s| {
            let n = s.get("name").and_then(Value::as_str).unwrap_or("");
            let u = s.get("uuid").and_then(Value::as_str).unwrap_or("");
            n == OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME || u == OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID
        });
        let window_capture_uuid = wc_idx
            .and_then(|i| sources[i].get("uuid").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID.to_string());

        let mut input_sources: HashMap<String, scene_json::InputOverlaySourceRef> = HashMap::new();
        if use_input_overlay {
            let kb_files = scene_json::input_overlay_member_files(OVERLAY_SCENE_WASD_SOURCE_NAME, Some(settings));
            let ms_files = scene_json::input_overlay_member_files(OVERLAY_SCENE_MOUSE_SOURCE_NAME, Some(settings));
            let specs = [
                (
                    OVERLAY_SCENE_WASD_SOURCE_NAME,
                    kb_files.as_ref().map(|f| f.sheet.as_str()).unwrap_or(""),
                    kb_files.as_ref().map(|f| f.json.as_str()).unwrap_or(""),
                ),
                (
                    OVERLAY_SCENE_MOUSE_SOURCE_NAME,
                    ms_files.as_ref().map(|f| f.sheet.as_str()).unwrap_or(""),
                    ms_files.as_ref().map(|f| f.json.as_str()).unwrap_or(""),
                ),
            ];
            for (name, img, lay) in specs {
                let existing_pos = sources
                    .iter()
                    .position(|s| s.get("name").and_then(Value::as_str) == Some(name));
                let input_uuid = existing_pos
                    .and_then(|i| sources[i].get("uuid").and_then(Value::as_str))
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                if let Some(pos) = existing_pos {
                    if let Some(sobj) = sources[pos].as_object_mut() {
                        scene_json::set_input_overlay_source_json(sobj, name, &input_uuid, img, lay)?;
                        scene_json::set_overlay_opacity_source_json(sobj, settings);
                    }
                } else {
                    let mut sobj = Map::new();
                    scene_json::set_input_overlay_source_json(&mut sobj, name, &input_uuid, img, lay)?;
                    scene_json::set_overlay_opacity_source_json(&mut sobj, settings);
                    sources.push(Value::Object(sobj));
                }
                input_sources.insert(
                    name.to_string(),
                    scene_json::InputOverlaySourceRef { uuid: input_uuid, id: 0 },
                );
            }
        } else {
            sources.retain(|s| {
                !input_source_names.contains(&s.get("name").and_then(Value::as_str).unwrap_or(""))
            });
            groups.retain(|g| {
                g.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME)
                    && g.get("uuid").and_then(Value::as_str) != Some(input_group_uuid.as_str())
            });
            input_group_idx = None;
        }

        if use_bongo {
            let b_pos = sources
                .iter()
                .position(|s| s.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_BONGO_SOURCE_NAME))
                .or_else(|| {
                    sources.iter().position(|s| {
                        scene_json::is_bongo_input_kind(s.get("id").and_then(Value::as_str).unwrap_or(""))
                    })
                });
            if bongo_uuid.trim().is_empty() {
                bongo_uuid = uuid::Uuid::new_v4().to_string();
            }
            if let Some(pos) = b_pos {
                if let Some(sobj) = sources[pos].as_object_mut() {
                    scene_json::set_bongo_source_json(sobj, &bongo_uuid, settings);
                    scene_json::set_overlay_opacity_source_json(sobj, settings);
                }
            } else {
                let mut sobj = Map::new();
                scene_json::set_bongo_source_json(&mut sobj, &bongo_uuid, settings);
                scene_json::set_overlay_opacity_source_json(&mut sobj, settings);
                sources.push(Value::Object(sobj));
            }
        } else {
            sources.retain(|s| {
                let n = s.get("name").and_then(Value::as_str).unwrap_or("");
                let id = s.get("id").and_then(Value::as_str).unwrap_or("");
                let u = s.get("uuid").and_then(Value::as_str).unwrap_or("");
                n != OVERLAY_SCENE_BONGO_SOURCE_NAME
                    && !scene_json::is_bongo_input_kind(id)
                    && (bongo_uuid.trim().is_empty() || u != bongo_uuid)
            });
        }

        let wc_pos = sources.iter().position(|s| {
            let n = s.get("name").and_then(Value::as_str).unwrap_or("");
            let u = s.get("uuid").and_then(Value::as_str).unwrap_or("");
            n == OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME || u == window_capture_uuid
        });
        if let Some(pos) = wc_pos {
            if let Some(sobj) = sources[pos].as_object_mut() {
                scene_json::set_window_capture_source_json(sobj, &window_capture_uuid, settings);
            }
        } else {
            sources.push(scene_json::new_window_capture_source_json(&window_capture_uuid, settings));
        }

        for src in &mut sources {
            let Some(sobj) = src.as_object_mut() else { continue };
            set_capture_cursor_source_json(sobj, settings);
            let sname = sobj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            if overlay_scene::motion_blur_filter_uuid(&sname).is_none() {
                continue;
            }
            if use_motion_blur {
                scene_json::set_motion_blur_source_json(sobj, true, mb_strength);
            } else {
                scene_json::remove_motion_blur_source_json(sobj);
            }
        }

        let wc_visible = settings.get("screenshareCaptureMode").and_then(Value::as_str) == Some("game_window");
        for src in &mut sources {
            let Some(sobj) = src.as_object_mut() else { continue };
            if sobj.get("id").and_then(Value::as_str) != Some("scene") {
                continue;
            }
            let Some(scene_settings) = sobj.get_mut("settings").and_then(Value::as_object_mut) else {
                continue;
            };
            let Some(mut items) = scene_settings.remove("items").and_then(|v| match v {
                Value::Array(a) => Some(a),
                _ => None,
            }) else {
                continue;
            };

            if !use_input_overlay {
                items.retain(|item| {
                    let n = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let su = item.get("source_uuid").and_then(Value::as_str).unwrap_or("");
                    !input_source_names.contains(&n)
                        && n != OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME
                        && su != input_group_uuid
                        && !existing_input_uuids.contains(su)
                });
            }
            if !use_bongo {
                items.retain(|item| {
                    let n = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let su = item.get("source_uuid").and_then(Value::as_str).unwrap_or("");
                    n != OVERLAY_SCENE_BONGO_SOURCE_NAME && (bongo_uuid.trim().is_empty() || su != bongo_uuid)
                });
            }

            let mut found_bongo = false;
            let mut found_wasd = false;
            let mut found_mouse = false;
            let mut found_group = false;
            let mut found_wc = false;

            for item in &mut items {
                let Some(iobj) = item.as_object_mut() else { continue };
                let name = iobj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let su = iobj.get("source_uuid").and_then(Value::as_str).unwrap_or("").to_string();
                if name == OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME
                    || name == OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME
                {
                    scene_json::set_main_capture_scene_item_json(iobj, &name, preset);
                } else if name == OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME || su == window_capture_uuid {
                    scene_json::set_window_capture_scene_item_json(iobj, &window_capture_uuid, preset, wc_visible);
                    found_wc = true;
                } else if name == OVERLAY_SCENE_WASD_SOURCE_NAME || name == OVERLAY_SCENE_MOUSE_SOURCE_NAME {
                    let input_uuid = input_sources
                        .get(&name)
                        .map(|r| r.uuid.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(su);
                    scene_json::set_input_overlay_scene_item_json(
                        iobj,
                        &name,
                        preset,
                        use_input_overlay,
                        &input_uuid,
                        true,
                        Some(settings),
                    );
                    if name == OVERLAY_SCENE_WASD_SOURCE_NAME {
                        found_wasd = true;
                    } else {
                        found_mouse = true;
                    }
                    if let Some(r) = input_sources.get_mut(&name) {
                        r.id = iobj.get("id").and_then(Value::as_i64).unwrap_or(0);
                    }
                } else if name == OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME || su == input_group_uuid {
                    scene_json::set_input_overlay_group_scene_item_json(
                        iobj,
                        &input_group_uuid,
                        preset,
                        use_input_overlay,
                        Some(settings),
                    );
                    found_group = true;
                } else if name == OVERLAY_SCENE_BONGO_SOURCE_NAME || (!bongo_uuid.is_empty() && su == bongo_uuid) {
                    scene_json::set_bongo_scene_item_json(iobj, &bongo_uuid, preset, use_bongo, Some(settings));
                    found_bongo = true;
                }
            }

            if !found_wc {
                let mut new_item = Map::new();
                new_item.insert("id".into(), json!(scene_json::get_next_json_scene_item_id(&items)));
                scene_json::set_window_capture_scene_item_json(
                    &mut new_item,
                    &window_capture_uuid,
                    preset,
                    wc_visible,
                );
                let insert_at = items
                    .iter()
                    .position(|i| i.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME))
                    .map(|i| i + 1)
                    .unwrap_or(0);
                items.insert(insert_at, Value::Object(new_item));
                scene_settings.insert("id_counter".into(), json!(scene_json::get_next_json_scene_item_id(&items)));
            }
            scene_json::move_json_scene_item_after(
                &mut items,
                OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
                OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
            );
            if use_bongo && !found_bongo {
                let mut new_item = Map::new();
                new_item.insert("id".into(), json!(scene_json::get_next_json_scene_item_id(&items)));
                scene_json::set_bongo_scene_item_json(&mut new_item, &bongo_uuid, preset, true, Some(settings));
                items.push(Value::Object(new_item));
                scene_settings.insert("id_counter".into(), json!(scene_json::get_next_json_scene_item_id(&items)));
            }
            if use_input_overlay {
                for (name, found) in [
                    (OVERLAY_SCENE_WASD_SOURCE_NAME, found_wasd),
                    (OVERLAY_SCENE_MOUSE_SOURCE_NAME, found_mouse),
                ] {
                    if found {
                        continue;
                    }
                    let src_uuid = input_sources
                        .get(name)
                        .map(|r| r.uuid.clone())
                        .ok_or_else(|| format!("Input overlay source was not prepared for {name}."))?;
                    let next_id = scene_json::get_next_json_scene_item_id(&items);
                    let mut new_item = Map::new();
                    new_item.insert("id".into(), json!(next_id));
                    scene_json::set_input_overlay_scene_item_json(
                        &mut new_item,
                        name,
                        preset,
                        true,
                        &src_uuid,
                        true,
                        Some(settings),
                    );
                    if let Some(r) = input_sources.get_mut(name) {
                        r.id = next_id;
                    }
                    items.push(Value::Object(new_item));
                    scene_settings.insert("id_counter".into(), json!(scene_json::get_next_json_scene_item_id(&items)));
                }
                let grp_pos = match input_group_idx {
                    Some(pos) => pos,
                    None => {
                        groups.push(json!({}));
                        let pos = groups.len() - 1;
                        input_group_idx = Some(pos);
                        pos
                    }
                };
                if let Some(gobj) = groups[grp_pos].as_object_mut() {
                    scene_json::set_input_overlay_group_source_json(
                        gobj,
                        &input_group_uuid,
                        &input_sources,
                        Some(settings),
                    );
                }
                if !found_group {
                    let mut grp_item = Map::new();
                    grp_item.insert("id".into(), json!(scene_json::get_next_json_scene_item_id(&items)));
                    scene_json::set_input_overlay_group_scene_item_json(
                        &mut grp_item,
                        &input_group_uuid,
                        preset,
                        true,
                        Some(settings),
                    );
                    items.push(Value::Object(grp_item));
                    scene_settings.insert("id_counter".into(), json!(scene_json::get_next_json_scene_item_id(&items)));
                }
            }
            scene_settings.insert("items".into(), Value::Array(items));
        }

        root_obj.insert("sources".into(), Value::Array(sources));
        root_obj.insert("groups".into(), Value::Array(groups));
        let json_text = data.to_string();
        config::write_utf8(&path, &json_text).map_err(|e| e.to_string())?;
        let pending_path = PathBuf::from(format!(
            "{}{}",
            path.to_string_lossy(),
            constants::PENDING_SCENE_SUFFIX
        ));
        if let Err(e) = config::write_utf8(&pending_path, &json_text) {
            log::write(&format!("SetOverlaySceneFile: could not stage pending scene: {e}"));
        }
        Ok(path.to_string_lossy().to_string())
    })();
    match run {
        Ok(p) => json!({ "ok": true, "path": p }),
        Err(msg) => json!({ "ok": false, "message": msg }),
    }
}

// candidate target resolution and live visual updates
pub fn get_overlay_source_names(overlay_style: &str) -> &'static [&'static str] {
    match overlay_style {
        "bongo_cat" => &[OVERLAY_SCENE_BONGO_SOURCE_NAME],
        "input_overlay" => &[
            OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME,
            OVERLAY_SCENE_WASD_SOURCE_NAME,
            OVERLAY_SCENE_MOUSE_SOURCE_NAME,
        ],
        _ => &[],
    }
}

pub fn get_overlay_candidate_source_names(overlay_style: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for &n in get_overlay_source_names(overlay_style) {
        if !names.iter().any(|x| x == n) {
            names.push(n.to_string());
        }
    }
    for style in ["bongo_cat", "input_overlay"] {
        for &n in get_overlay_source_names(style) {
            if !names.iter().any(|x| x == n) {
                names.push(n.to_string());
            }
        }
    }
    names
}

fn add_unique(list: &mut Vec<String>, name: &str) {
    if !name.trim().is_empty() && !list.iter().any(|x| x == name) {
        list.push(name.to_string());
    }
}

pub fn test_scene_item_visible(item: Option<&Value>) -> bool {
    let Some(item) = item else { return false };
    item.get("sceneItemEnabled").and_then(Value::as_bool).unwrap_or(true)
}

pub fn get_ordered_overlay_candidate_source_names(overlay_style: &str) -> Vec<String> {
    let candidates = get_overlay_candidate_source_names(overlay_style);
    let mut ordered = Vec::new();
    let mut items: Vec<Value> = Vec::new();
    let scene = schema::get_scene_name();
    if scene.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(sn) = scene.get("name").and_then(Value::as_str)
    {
        let ir = schema::get_scene_items(sn);
        if ir.get("ok").and_then(Value::as_bool) == Some(true)
            && let Some(arr) = ir.get("items").and_then(Value::as_array)
        {
            items = arr.clone();
        }
    }
    if !items.is_empty() {
        for name in &candidates {
            if let Some(item) = schema::find_scene_item(Some(&items), name)
                && test_scene_item_visible(Some(&item))
            {
                add_unique(&mut ordered, name);
            }
        }
        for name in &candidates {
            if schema::find_scene_item(Some(&items), name).is_some() {
                add_unique(&mut ordered, name);
            }
        }
    }
    for name in &candidates {
        add_unique(&mut ordered, name);
    }
    ordered
}

pub fn get_live_overlay_opacity_percent(settings: &Value) -> Value {
    let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");
    for name in get_ordered_overlay_candidate_source_names(style) {
        let filters = get_source_filter_list_live(&name);
        if filters.get("ok").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let info = get_overlay_opacity_live_filter_info(
            filters.get("filters").and_then(Value::as_array).map(Vec::as_slice),
        );
        if info.get("found").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if let Some(op) = get_overlay_opacity_percent_from_filter_settings(
            info.get("settings").and_then(Value::as_object),
        ) {
            return json!({
                "ok": true,
                "opacity": op,
                "sourceName": name,
                "filterName": info["name"],
            });
        }
    }
    json!({ "ok": false, "opacity": Value::Null, "sourceName": "", "filterName": "" })
}

fn get_existing_input_overlay_scale_targets(items: &[Value], visible_only: bool) -> Vec<String> {
    if let Some(grp) = schema::find_scene_item(Some(items), OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME)
        && (!visible_only || test_scene_item_visible(Some(&grp)))
    {
        return vec![OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME.to_string()];
    }
    let mut targets = Vec::new();
    for name in [OVERLAY_SCENE_WASD_SOURCE_NAME, OVERLAY_SCENE_MOUSE_SOURCE_NAME] {
        if let Some(item) = schema::find_scene_item(Some(items), name)
            && (!visible_only || test_scene_item_visible(Some(&item)))
        {
            targets.push(name.to_string());
        }
    }
    targets
}

pub fn get_overlay_scale_scene_item_names(items: &[Value], overlay_style: &str) -> Vec<String> {
    if overlay_style == "bongo_cat"
        && schema::find_scene_item(Some(items), OVERLAY_SCENE_BONGO_SOURCE_NAME).is_some()
    {
        return vec![OVERLAY_SCENE_BONGO_SOURCE_NAME.to_string()];
    }
    if overlay_style == "input_overlay" {
        let t = get_existing_input_overlay_scale_targets(items, false);
        if !t.is_empty() {
            return t;
        }
    }
    let bongo = schema::find_scene_item(Some(items), OVERLAY_SCENE_BONGO_SOURCE_NAME);
    if bongo.as_ref().is_some_and(|b| test_scene_item_visible(Some(b))) {
        return vec![OVERLAY_SCENE_BONGO_SOURCE_NAME.to_string()];
    }
    let vis_input = get_existing_input_overlay_scale_targets(items, true);
    if !vis_input.is_empty() {
        return vis_input;
    }
    if bongo.is_some() {
        return vec![OVERLAY_SCENE_BONGO_SOURCE_NAME.to_string()];
    }
    get_existing_input_overlay_scale_targets(items, false)
}

pub fn get_overlay_opacity_source_targets(overlay_style: &str) -> Vec<String> {
    let names = get_ordered_overlay_candidate_source_names(overlay_style);
    if names.is_empty() {
        return Vec::new();
    }
    let style_names = get_overlay_source_names(overlay_style);
    let mut carrying = Vec::new();
    let mut first_carrying: Option<String> = None;
    for name in &names {
        let filters = get_source_filter_list_live(name);
        if filters.get("ok").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let m = get_overlay_opacity_live_filter_info(
            filters.get("filters").and_then(Value::as_array).map(Vec::as_slice),
        );
        if m.get("found").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if first_carrying.is_none() {
            first_carrying = Some(name.clone());
        }
        if style_names.iter().any(|&sn| sn == name) {
            carrying.push(name.clone());
        }
    }
    if !carrying.is_empty() {
        return carrying;
    }
    if let Some(fc) = first_carrying {
        return vec![fc];
    }
    if overlay_style == "input_overlay" {
        let fb: Vec<String> = [OVERLAY_SCENE_WASD_SOURCE_NAME, OVERLAY_SCENE_MOUSE_SOURCE_NAME]
            .iter()
            .filter(|&&n| test_source_exists_for_filters(n))
            .map(|&n| n.to_string())
            .collect();
        if !fb.is_empty() {
            return fb;
        }
    }
    if overlay_style == "bongo_cat" && test_source_exists_for_filters(OVERLAY_SCENE_BONGO_SOURCE_NAME) {
        return vec![OVERLAY_SCENE_BONGO_SOURCE_NAME.to_string()];
    }
    for name in names {
        if test_source_exists_for_filters(&name) {
            return vec![name];
        }
    }
    Vec::new()
}

pub fn apply_overlay_scale_live(previous: &Value, settings: &Value) -> Value {
    let mut warnings = Vec::new();
    let mut applied = Vec::new();
    let prev_s = scene_json::overlay_scale_factor(Some(previous));
    let next_s = scene_json::overlay_scale_factor(Some(settings));
    if prev_s <= 0.0 || (next_s - prev_s).abs() < 0.0001 {
        return json!({ "ok": true, "applied": applied, "warnings": warnings });
    }
    let scene = schema::get_scene_name();
    if scene.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = scene.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "applied": applied,
            "warnings": [locales::message("settings.overlaySizeSceneLookupFailedError", &[("error", err)])],
        });
    }
    let scene_name = scene.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let items_res = schema::get_scene_items(&scene_name);
    if items_res.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = items_res.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "applied": applied,
            "warnings": [locales::message("settings.overlaySizeSceneItemsFailedError", &[("error", err)])],
        });
    }
    let items = items_res
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let preset = recording::get_preset_spec(
        settings.get("recordingPreset").and_then(Value::as_str).unwrap_or(""),
        settings,
    );
    let ratio = next_s / prev_s;
    let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");
    for name in get_overlay_scale_scene_item_names(&items, style) {
        let Some(item) = schema::find_scene_item(Some(&items), &name) else {
            continue;
        };
        let r = schema::set_scene_item_scaled_from_current(&scene_name, Some(&item), ratio, Some(&preset));
        if r.get("ok").and_then(Value::as_bool) == Some(true) {
            if r.get("skipped").and_then(Value::as_bool) != Some(true) {
                applied.push(format!("{name} size"));
            }
        } else {
            let err = r.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message(
                "settings.couldNotResizeNameError",
                &[("name", name), ("error", err)],
            ));
        }
    }
    json!({ "ok": warnings.is_empty(), "applied": applied, "warnings": warnings })
}

fn overlay_box_size(overlay_style: &str, settings: &Value) -> (f64, f64) {
    if overlay_style == "bongo_cat" {
        (OVERLAY_SCENE_BONGO_SOURCE_WIDTH, OVERLAY_SCENE_BONGO_SOURCE_HEIGHT)
    } else {
        crate::settings::input_overlay_layouts::group_size(Some(settings))
    }
}

pub fn mirror_transform_in_place(
    current: &Map<String, Value>,
    overlay_style: &str,
    settings: &Value,
) -> Map<String, Value> {
    let (w, h) = overlay_box_size(overlay_style, settings);
    overlay_scene::mirror_transform(current, w, h)
}

pub fn apply_overlay_rotation_live(settings: &Value) -> Value {
    let mut warnings = Vec::new();
    let mut applied = Vec::new();
    let scene = schema::get_scene_name();
    if scene.get("ok").and_then(Value::as_bool) != Some(true) {
        return scene;
    }
    let scene_name = scene.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let items_res = schema::get_scene_items(&scene_name);
    if items_res.get("ok").and_then(Value::as_bool) != Some(true) {
        return items_res;
    }
    let items = items_res
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");
    let angle = settings.get("overlayRotation").and_then(Value::as_i64).unwrap_or(0) as f64;
    for name in get_overlay_scale_scene_item_names(&items, style) {
        let item = schema::find_scene_item(Some(&items), &name);
        let cur = schema::get_scene_item_transform_live(&scene_name, item.as_ref());
        let Some(t) = cur.get("transform").and_then(Value::as_object) else {
            warnings.push(locales::message("settings.couldNotReadNameRotation", &[("name", name)]));
            continue;
        };
        if cur.get("ok").and_then(Value::as_bool) != Some(true) {
            warnings.push(locales::message("settings.couldNotReadNameRotation", &[("name", name)]));
            continue;
        }
        let rot = overlay_scene::rotate_transform(t, angle, 0.0, 0.0);
        let r = schema::set_scene_item_transform(&scene_name, item.as_ref(), &rot);
        if r.get("ok").and_then(Value::as_bool) == Some(true) {
            applied.push(format!("{name} rotation"));
        } else {
            let err = r.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message(
                "settings.couldNotRotateNameError",
                &[("name", name), ("error", err)],
            ));
        }
    }
    json!({ "ok": warnings.is_empty(), "applied": applied, "warnings": warnings })
}

pub fn apply_overlay_flip_live(previous: &Value, settings: &Value) -> Value {
    let mut warnings = Vec::new();
    let mut applied = Vec::new();
    if previous.get("overlayFlipH").and_then(Value::as_bool).unwrap_or(false)
        == settings.get("overlayFlipH").and_then(Value::as_bool).unwrap_or(false)
    {
        return json!({ "ok": true, "applied": applied, "warnings": warnings });
    }
    let scene = schema::get_scene_name();
    if scene.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = scene.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "applied": applied,
            "warnings": [locales::message("settings.overlayFlipSceneLookupFailedError", &[("error", err)])],
        });
    }
    let scene_name = scene.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let items_res = schema::get_scene_items(&scene_name);
    let items = items_res
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");
    let Some(item_name) = schema::overlay_item_name_for_style(style) else {
        return json!({ "ok": true, "applied": applied, "warnings": warnings });
    };
    let Some(item) = schema::find_scene_item(Some(&items), item_name) else {
        return json!({ "ok": true, "applied": applied, "warnings": warnings });
    };
    let cur = schema::get_scene_item_transform_live(&scene_name, Some(&item));
    let Some(t) = cur.get("transform").and_then(Value::as_object) else {
        let err = cur.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "applied": applied,
            "warnings": [locales::message("settings.overlayFlipPositionFailedError", &[("name", item_name.to_string()), ("error", err)])],
        });
    };
    let mirrored = mirror_transform_in_place(t, style, settings);
    let r = schema::set_scene_item_transform(&scene_name, Some(&item), &mirrored);
    if r.get("ok").and_then(Value::as_bool) == Some(true) {
        applied.push(format!("{item_name} flip"));
    } else {
        let err = r.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message(
            "settings.couldNotFlipItemnameError",
            &[("itemName", item_name.to_string()), ("error", err)],
        ));
    }
    json!({ "ok": warnings.is_empty(), "applied": applied, "warnings": warnings })
}

pub fn apply_overlay_opacity_for_style_live(settings: &Value) -> Value {
    let mut warnings = Vec::new();
    let mut applied = Vec::new();
    let opacity = scene_json::overlay_opacity_value(Some(settings));
    let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");
    for name in get_overlay_opacity_source_targets(style) {
        let r = apply_overlay_opacity_live(&name, opacity, Some(settings));
        if r.get("ok").and_then(Value::as_bool) == Some(true) {
            applied.push(format!("{name} opacity"));
        } else {
            let err = r.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message(
                "settings.couldNotSetNameOpacityError",
                &[("name", name), ("error", err)],
            ));
        }
    }
    json!({ "ok": warnings.is_empty(), "applied": applied, "warnings": warnings })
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

pub fn apply_overlay_visual_settings_live(previous: &Value, settings: &Value) -> Value {
    let mut warnings = Vec::new();
    let mut applied = Vec::new();
    if previous.get("overlayScale") != settings.get("overlayScale") {
        let scale = apply_overlay_scale_live(previous, settings);
        extend_strings(&mut applied, scale.get("applied"));
        extend_strings(&mut warnings, scale.get("warnings"));
    }
    if previous.get("overlayFlipH") != settings.get("overlayFlipH") {
        let flip = apply_overlay_flip_live(previous, settings);
        extend_strings(&mut applied, flip.get("applied"));
        extend_strings(&mut warnings, flip.get("warnings"));
    }
    if previous.get("overlayRotation") != settings.get("overlayRotation") {
        let rot = apply_overlay_rotation_live(settings);
        extend_strings(&mut applied, rot.get("applied"));
        extend_strings(&mut warnings, rot.get("warnings"));
        if rot.get("ok").and_then(Value::as_bool) != Some(true) && rot.get("warnings").is_none() {
            let err = rot.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message("settings.couldNotRotateOverlayError", &[("error", err)]));
        }
    }
    let color_changed = previous.get("overlayOpacity") != settings.get("overlayOpacity")
        || previous.get("overlayHueShift") != settings.get("overlayHueShift")
        || previous.get("overlayColorMultiply") != settings.get("overlayColorMultiply")
        || previous.get("overlayColorAdd") != settings.get("overlayColorAdd");
    if color_changed {
        let op = apply_overlay_opacity_for_style_live(settings);
        extend_strings(&mut applied, op.get("applied"));
        extend_strings(&mut warnings, op.get("warnings"));
    }
    json!({ "ok": warnings.is_empty(), "applied": applied, "warnings": warnings })
}

pub fn test_overlay_color_request(incoming: &Map<String, Value>) -> bool {
    ["overlayOpacity", "overlayHueShift", "overlayColorMultiply", "overlayColorAdd"]
        .iter()
        .any(|k| incoming.contains_key(*k))
}

fn capture_overlay_baseline(settings: &Value) -> Value {
    let preset = recording::get_preset_spec(
        settings.get("recordingPreset").and_then(Value::as_str).unwrap_or(""),
        settings,
    );
    let mut transforms = Map::new();
    let scene = schema::get_scene_name();
    let mut scene_name = String::new();
    if scene.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(sn) = scene.get("name").and_then(Value::as_str)
    {
        scene_name = sn.to_string();
        let ir = schema::get_scene_items(sn);
        if ir.get("ok").and_then(Value::as_bool) == Some(true)
            && let Some(items) = ir.get("items").and_then(Value::as_array)
        {
            let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");
            for name in get_overlay_scale_scene_item_names(items, style) {
                let Some(item) = schema::find_scene_item(Some(items), &name) else {
                    continue;
                };
                let cur = schema::get_scene_item_transform_live(sn, Some(&item));
                if cur.get("ok").and_then(Value::as_bool) == Some(true)
                    && let Some(t) = cur.get("transform")
                    && !t.is_null()
                {
                    transforms.insert(name, json!({ "item": item, "transform": t }));
                }
            }
        }
    }
    json!({
        "settings": settings,
        "preset": preset,
        "sceneName": scene_name,
        "transforms": Value::Object(transforms),
    })
}

fn apply_overlay_geometry_live(baseline: &Value, settings: &Value) -> Value {
    let mut warnings = Vec::new();
    let mut applied = Vec::new();
    let scene_name = baseline.get("sceneName").and_then(Value::as_str).unwrap_or("");
    if scene_name.trim().is_empty() {
        return json!({ "ok": true, "applied": applied, "warnings": warnings });
    }
    let base_settings = baseline.get("settings").unwrap();
    let scale_changed = base_settings.get("overlayScale") != settings.get("overlayScale");
    let flip_changed = base_settings.get("overlayFlipH") != settings.get("overlayFlipH");
    let rot_changed = base_settings.get("overlayRotation") != settings.get("overlayRotation");
    if !scale_changed && !flip_changed && !rot_changed {
        return json!({ "ok": true, "applied": applied, "warnings": warnings });
    }

    let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");
    let transforms = baseline.get("transforms").and_then(Value::as_object);
    if scale_changed {
        let mut base_scale = scene_json::overlay_scale_factor(Some(base_settings));
        if base_scale <= 0.0 {
            base_scale = 1.0;
        }
        let ratio = scene_json::overlay_scale_factor(Some(settings)) / base_scale;
        let preset = baseline.get("preset").cloned().unwrap_or_else(|| {
            recording::get_preset_spec(
                settings.get("recordingPreset").and_then(Value::as_str).unwrap_or(""),
                settings,
            )
        });
        if let Some(tmap) = transforms {
            for (name, entry) in tmap {
                if let Some(t) = entry.get("transform").and_then(Value::as_object) {
                    let scaled = schema::get_scaled_transform_from_current(t, ratio, Some(&preset));
                    let rs = schema::set_scene_item_transform(scene_name, entry.get("item"), &scaled);
                    if rs.get("ok").and_then(Value::as_bool) == Some(true) {
                        if !flip_changed {
                            applied.push(format!("{name} size"));
                        }
                    } else {
                        let err = rs.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                        warnings.push(locales::message(
                            "settings.couldNotPreviewNameSizeError",
                            &[("name", name.clone()), ("error", err)],
                        ));
                    }
                }
            }
        }
    }

    if flip_changed
        && let Some(item_name) = schema::overlay_item_name_for_style(style)
    {
        let item = transforms
            .and_then(|m| m.get(item_name))
            .and_then(|e| e.get("item"))
            .cloned()
            .or_else(|| {
                let ir = schema::get_scene_items(scene_name);
                schema::find_scene_item(
                    ir.get("items").and_then(Value::as_array).map(Vec::as_slice),
                    item_name,
                )
            });
        if let Some(item) = item {
            let cur = schema::get_scene_item_transform_live(scene_name, Some(&item));
            if cur.get("ok").and_then(Value::as_bool) == Some(true)
                && let Some(t) = cur.get("transform").and_then(Value::as_object)
            {
                let mirrored = mirror_transform_in_place(t, style, settings);
                let rf = schema::set_scene_item_transform(scene_name, Some(&item), &mirrored);
                if rf.get("ok").and_then(Value::as_bool) == Some(true) {
                    applied.push(format!("{item_name} flip"));
                } else {
                    let err = rf.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                    warnings.push(locales::message(
                        "settings.couldNotPreviewItemnameFlipError",
                        &[("itemName", item_name.to_string()), ("error", err)],
                    ));
                }
            } else {
                let err = cur.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                warnings.push(locales::message(
                    "settings.couldNotReadItemnameToFlip",
                    &[("itemName", item_name.to_string()), ("error", err)],
                ));
            }
        }
    }

    if rot_changed {
        let rot = apply_overlay_rotation_live(settings);
        extend_strings(&mut applied, rot.get("applied"));
        extend_strings(&mut warnings, rot.get("warnings"));
        if rot.get("ok").and_then(Value::as_bool) != Some(true) && rot.get("warnings").is_none() {
            let err = rot.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message("settings.couldNotPreviewOverlayRotationError", &[("error", err)]));
        }
    }

    json!({ "ok": warnings.is_empty(), "applied": applied, "warnings": warnings })
}

const OVERLAY_PREVIEW_KEYS: &[&str] = &[
    "overlayOpacity",
    "overlayScale",
    "overlayRotation",
    "overlayFlipH",
    "overlayHueShift",
    "overlayColorMultiply",
    "overlayColorAdd",
];

pub fn overlay_preview_from_request(body: &str) -> Result<Value, String> {
    store::with_save_apply_lock(|| {
        if body.trim().is_empty() {
            return Err(locales::message("settings.missingOverlayPreviewBody", &[]));
        }
        let parsed: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
        let Some(incoming) = parsed.as_object() else {
            return Err(locales::message("settings.missingOverlayPreviewBody", &[]));
        };
        if incoming.is_empty() {
            return Err(locales::message("settings.missingOverlayPreviewSetting", &[]));
        }
        for key in incoming.keys() {
            if !OVERLAY_PREVIEW_KEYS.contains(&key.as_str()) {
                return Err(locales::message("settings.unknownSettingName", &[("name", key.clone())]));
            }
        }
        let (baseline, settings) = store::with_gate(|| -> Result<_, String> {
            let mut current = schema::read_settings_checked()?;
            let baseline = capture_overlay_baseline(&schema::normalize_checked(&current)?);
            if let Some(obj) = current.as_object_mut() {
                for (k, v) in incoming {
                    obj.insert(k.clone(), v.clone());
                }
            }
            let settings = schema::normalize_checked(&current)?;
            schema::write_settings(&settings)?;
            Ok((baseline, settings))
        })?;

        let mut applied = Vec::new();
        let mut warnings = Vec::new();
        let geom = apply_overlay_geometry_live(&baseline, &settings);
        extend_strings(&mut applied, geom.get("applied"));
        extend_strings(&mut warnings, geom.get("warnings"));
        if test_overlay_color_request(incoming) {
            let op = apply_overlay_opacity_for_style_live(&settings);
            extend_strings(&mut applied, op.get("applied"));
            extend_strings(&mut warnings, op.get("warnings"));
        }
        Ok(json!({
            "ok": warnings.is_empty(),
            "settings": settings,
            "applied": applied,
            "warnings": warnings,
            "restartRequired": false,
            "restartReason": "",
        }))
    })
}
