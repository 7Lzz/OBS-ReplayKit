// discord share preview projector placement, inspect, disable, keep-alive and startup
use crate::discord::{projector_native, share_cable_mute, share_cover, share_window};
use crate::locales;
use crate::log;
use crate::obs_request;
use crate::shared::windows_env;
use crate::shared_values::{
    DEFAULT_DISCORD_PROJECTOR_TITLE_HINT, LIMIT_DISCORD_PROJECTOR_EDGES,
    LIMIT_DISCORD_PROJECTOR_TITLE_HINT_MAX_LENGTH,
};
use crate::state::state;
use crate::win32;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const KEEP_ALIVE_SECONDS: f64 = 30.0;
const KEEP_ALIVE_MAX_BACKOFF_SECONDS: f64 = 300.0;
const PARKED_CHECK_MS: u128 = 1000;

static DISABLE_PENDING: AtomicBool = AtomicBool::new(false);
// 0 waits for OBS, 1 is queued or running, 2 completed startup attempt
static STARTUP_STATE: AtomicI32 = AtomicI32::new(0);

#[derive(Clone, Debug)]
struct ParkedWindow {
    hwnd: i64,
    title: String,
    rect: ParkedRect,
}

#[derive(Default)]
struct KeepAliveState {
    parked_window: Option<ParkedWindow>,
    keep_alive_at: Option<Instant>,
    parked_check_at: Option<Instant>,
    failures: i32,
    early_park_used: bool,
}

fn keep_state() -> &'static Mutex<KeepAliveState> {
    static KS: OnceLock<Mutex<KeepAliveState>> = OnceLock::new();
    KS.get_or_init(|| Mutex::new(KeepAliveState::default()))
}

pub fn test_discord_screenshare_enabled(settings: &Value) -> bool {
    settings
        .get("discord_screenshare_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn get_projector_title(settings: Option<&Value>) -> String {
    let default_title = DEFAULT_DISCORD_PROJECTOR_TITLE_HINT;
    let Some(s) = settings else {
        return default_title.to_string();
    };
    let val = s
        .get("discord_projector_title_hint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if val.is_empty()
        || val.len() > LIMIT_DISCORD_PROJECTOR_TITLE_HINT_MAX_LENGTH as usize
        || val.chars().any(|c| (c as u32) < 0x20)
    {
        default_title.to_string()
    } else {
        val.to_string()
    }
}

pub fn get_projector_share_title(settings: Option<&Value>) -> String {
    format!("{} (Projector - Desktop Audio)", get_projector_title(settings))
}

fn get_obj_pos_int(obj: Option<&Value>, key: &str) -> i32 {
    let v = obj.and_then(|o| o.get(key));
    match v {
        Some(Value::Number(n)) => n.as_i64().filter(|&x| x > 0).unwrap_or(0) as i32,
        Some(Value::String(s)) => s.parse::<i32>().ok().filter(|&x| x > 0).unwrap_or(0),
        _ => 0,
    }
}

#[derive(Clone, Debug, Default)]
pub struct SizeResult {
    pub ok: bool,
    pub width: i32,
    pub height: i32,
    pub source: String,
    pub message: String,
}

pub fn get_obs_canvas_size() -> SizeResult {
    let video = obs_request::invoke("GetVideoSettings", None, 3000);
    if !video.ok {
        return SizeResult {
            ok: false,
            message: locales::message(
                "screenshare.obsVideoSettingsUnavailableError",
                &[("error", video.message.clone())],
            ),
            ..Default::default()
        };
    }
    let bw = get_obj_pos_int(video.data.as_ref(), "baseWidth");
    let bh = get_obj_pos_int(video.data.as_ref(), "baseHeight");
    if bw > 0 && bh > 0 {
        return SizeResult {
            ok: true,
            width: bw,
            height: bh,
            source: "obs_base_canvas".into(),
            message: String::new(),
        };
    }
    let ow = get_obj_pos_int(video.data.as_ref(), "outputWidth");
    let oh = get_obj_pos_int(video.data.as_ref(), "outputHeight");
    if ow > 0 && oh > 0 {
        return SizeResult {
            ok: true,
            width: ow,
            height: oh,
            source: "obs_output".into(),
            message: String::new(),
        };
    }
    SizeResult {
        ok: false,
        message: locales::message("screenshare.obsVideoSettingsDidNotInclude", &[]),
        ..Default::default()
    }
}

pub fn resolve_projector_window_size(settings: &Value, work_area: &MonitorWorkArea) -> SizeResult {
    let mut width = settings
        .get("discord_projector_width")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let mut height = settings
        .get("discord_projector_height")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    if width > 0 && height > 0 {
        return SizeResult {
            ok: true,
            width,
            height,
            source: "settings".into(),
            message: String::new(),
        };
    }
    let sw = if work_area.has_source_bounds { work_area.source_bounds_width } else { 0 };
    let sh = if work_area.has_source_bounds { work_area.source_bounds_height } else { 0 };
    if sw > 0 && sh > 0 {
        if width <= 0 {
            width = sw;
        }
        if height <= 0 {
            height = sh;
        }
        return SizeResult {
            ok: true,
            width,
            height,
            source: "primary_source_monitor".into(),
            message: String::new(),
        };
    }
    let canvas = get_obs_canvas_size();
    if canvas.ok {
        if width <= 0 {
            width = canvas.width;
        }
        if height <= 0 {
            height = canvas.height;
        }
        return SizeResult {
            ok: true,
            width,
            height,
            source: canvas.source,
            message: String::new(),
        };
    }
    SizeResult {
        ok: false,
        message: locales::message("screenshare.couldNotResolveAValidProjector", &[]),
        ..Default::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenBounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Clone, Debug, Default)]
pub struct MonitorWorkArea {
    pub ok: bool,
    pub message: String,
    pub index: i32,
    pub count: i32,
    pub source_index: i32,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub bounds_left: i32,
    pub bounds_top: i32,
    pub bounds_right: i32,
    pub bounds_bottom: i32,
    pub bounds_width: i32,
    pub bounds_height: i32,
    pub has_source_bounds: bool,
    pub source_bounds_left: i32,
    pub source_bounds_top: i32,
    pub source_bounds_right: i32,
    pub source_bounds_bottom: i32,
    pub source_bounds_width: i32,
    pub source_bounds_height: i32,
    pub all_screen_bounds: Vec<ScreenBounds>,
}

pub fn get_projector_monitor_work_area(monitor_index: i32) -> MonitorWorkArea {
    let screens = match windows_env::list_monitors() {
        Ok(list) => list,
        Err(err) => {
            return MonitorWorkArea {
                ok: false,
                message: locales::message("screenshare.couldNotReadMonitorWorkAreas", &[("error", err.clone())]),
                ..Default::default()
            };
        }
    };
    if screens.is_empty() {
        return MonitorWorkArea {
            ok: false,
            message: locales::message("screenshare.noRealMonitorWorkAreaWas", &[]),
            ..Default::default()
        };
    }
    let idx = if monitor_index <= 0 {
        screens
            .iter()
            .rposition(|s| !s.primary)
            .unwrap_or(screens.len() - 1)
    } else {
        ((monitor_index - 1) as usize).min(screens.len() - 1)
    };
    let area = screens[idx].work_area;
    let bounds = screens[idx].bounds;
    let source_idx = screens.iter().position(|s| s.primary);
    let mut result = MonitorWorkArea {
        ok: true,
        message: String::new(),
        index: (idx + 1) as i32,
        count: screens.len() as i32,
        source_index: source_idx.map(|i| (i + 1) as i32).unwrap_or(0),
        left: area.left(),
        top: area.top(),
        right: area.right(),
        bottom: area.bottom(),
        bounds_left: bounds.left(),
        bounds_top: bounds.top(),
        bounds_right: bounds.right(),
        bounds_bottom: bounds.bottom(),
        bounds_width: bounds.width,
        bounds_height: bounds.height,
        has_source_bounds: false,
        source_bounds_left: 0,
        source_bounds_top: 0,
        source_bounds_right: 0,
        source_bounds_bottom: 0,
        source_bounds_width: 0,
        source_bounds_height: 0,
        all_screen_bounds: Vec::with_capacity(screens.len()),
    };
    if let Some(si) = source_idx {
        let sb = screens[si].bounds;
        result.has_source_bounds = true;
        result.source_bounds_left = sb.left();
        result.source_bounds_top = sb.top();
        result.source_bounds_right = sb.right();
        result.source_bounds_bottom = sb.bottom();
        result.source_bounds_width = sb.width;
        result.source_bounds_height = sb.height;
    }
    for s in &screens {
        result.all_screen_bounds.push(ScreenBounds {
            left: s.bounds.left(),
            top: s.bounds.top(),
            right: s.bounds.right(),
            bottom: s.bounds.bottom(),
        });
    }
    result
}

#[derive(Clone, Debug)]
pub struct ParkedRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub visible_pixels: i32,
    pub edge: String,
}

#[derive(Clone, Debug)]
pub struct InspectRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

fn overlaps(a: ScreenBounds, b: ScreenBounds) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

fn screen_bounds_list(w: &MonitorWorkArea) -> Vec<ScreenBounds> {
    let mut list: Vec<ScreenBounds> = w
        .all_screen_bounds
        .iter()
        .copied()
        .filter(|b| b.right > b.left && b.bottom > b.top)
        .collect();
    if list.is_empty() {
        list.push(ScreenBounds {
            left: w.left,
            top: w.top,
            right: w.right,
            bottom: w.bottom,
        });
    }
    list
}

pub fn get_discord_projector_parked_rect(
    work_area: &MonitorWorkArea,
    window_width: i32,
    window_height: i32,
    edge: &str,
    visible_pixels: i32,
) -> Result<ParkedRect, String> {
    if work_area.right <= work_area.left || work_area.bottom <= work_area.top {
        return Err(locales::message("screenshare.monitorWorkAreaIsInvalid", &[]));
    }
    let edge_val = edge.trim().to_ascii_lowercase();
    if !LIMIT_DISCORD_PROJECTOR_EDGES.contains(&edge_val.as_str()) {
        return Err(locales::message("screenshare.theShareWindowSideIsNotValid", &[]));
    }
    let main_left = if work_area.has_source_bounds { work_area.source_bounds_left } else { work_area.bounds_left };
    let main_top = if work_area.has_source_bounds { work_area.source_bounds_top } else { work_area.bounds_top };
    let src_w = if work_area.has_source_bounds { work_area.source_bounds_width } else { work_area.bounds_width };
    let src_h = if work_area.has_source_bounds { work_area.source_bounds_height } else { work_area.bounds_height };
    if src_w < 1 || src_h < 1 {
        return Err(locales::message("screenshare.projectorSourceMonitorBoundsAreInvalid", &[]));
    }
    let width = if window_width > 0 { window_width } else { src_w };
    let height = if window_height > 0 { window_height } else { src_h };

    let dx = (work_area.bounds_left as i64 + work_area.bounds_right as i64)
        - (2i64 * main_left as i64 + src_w as i64);
    let dy = (work_area.bounds_top as i64 + work_area.bounds_bottom as i64)
        - (2i64 * main_top as i64 + src_h as i64);
    let side = if dx != 0 || dy != 0 {
        if dx.abs() >= dy.abs() {
            if dx > 0 { "right" } else { "left" }
        } else if dy > 0 {
            "bottom"
        } else {
            "top"
        }
    } else {
        edge_val.as_str()
    };

    let screens = screen_bounds_list(work_area);
    let visible = visible_pixels.max(0).min(width.min(height));
    if visible > 0 {
        let left_corner = side == "left" || side == "top";
        let sx = if left_corner {
            work_area.bounds_left - width + visible
        } else {
            work_area.bounds_right - visible
        };
        let sy = if side == "top" {
            work_area.bounds_top - height + visible
        } else {
            work_area.bounds_bottom - visible
        };
        let corner = ScreenBounds {
            left: sx,
            top: sy,
            right: sx + width,
            bottom: sy + height,
        };
        let covers_other = screens.iter().any(|b| {
            let is_self = b.left == work_area.bounds_left
                && b.top == work_area.bounds_top
                && b.right == work_area.bounds_right
                && b.bottom == work_area.bounds_bottom;
            !is_self && overlaps(corner, *b)
        });
        if !covers_other {
            return Ok(ParkedRect {
                x: sx,
                y: sy,
                width,
                height,
                edge: side.to_string(),
                visible_pixels: visible,
            });
        }
    }

    let mut x = work_area.bounds_left;
    let mut y = work_area.bounds_top;
    if side == "right" {
        x = screens.iter().map(|b| b.right).max().unwrap_or(x);
    } else if side == "left" {
        x = screens.iter().map(|b| b.left).min().unwrap_or(x) - width;
    } else if side == "top" {
        y = screens.iter().map(|b| b.top).min().unwrap_or(y) - height;
    } else {
        y = screens.iter().map(|b| b.bottom).max().unwrap_or(y);
    }
    Ok(ParkedRect {
        x,
        y,
        width,
        height,
        edge: side.to_string(),
        visible_pixels: 0,
    })
}

pub fn get_discord_projector_inspect_rect(
    work_area: &MonitorWorkArea,
    window_width: i32,
    window_height: i32,
) -> Result<InspectRect, String> {
    let (left, top, right, bottom) = (work_area.left, work_area.top, work_area.right, work_area.bottom);
    if right <= left || bottom <= top {
        return Err(locales::message("screenshare.monitorWorkAreaIsInvalid", &[]));
    }
    let work_w = (right - left).max(1);
    let work_h = (bottom - top).max(1);
    let max_w = ((work_w as f64 * 0.72).floor() as i32).max(320);
    let max_h = ((work_h as f64 * 0.72).floor() as i32).max(180);
    let mut width = window_width.max(320).min(max_w);
    let mut height = window_height.max(180).min(max_h);

    let aspect = 16.0 / 9.0;
    if (width as f64) / (height as f64) > aspect {
        width = (height as f64 * aspect).round() as i32;
    } else {
        height = (width as f64 / aspect).round() as i32;
    }
    let x = left + ((work_w - width) as f64 / 2.0).floor() as i32;
    let y = top + ((work_h - height) as f64 / 2.0).floor() as i32;
    Ok(InspectRect { x, y, width, height })
}

struct OpenProjectorResult {
    ok: bool,
    hwnd: i64,
    opened: bool,
    message: String,
}

fn ensure_window(settings: &Value, title_override: &str) -> OpenProjectorResult {
    let title = if title_override.trim().is_empty() {
        get_projector_share_title(Some(settings))
    } else {
        title_override.to_string()
    };
    let info = share_window::ensure_running(&title, share_window::keep_seconds(Some(settings)));
    if !info.ok || info.hwnd == 0 || !share_window::is_own_window(info.hwnd) {
        let message = if info.message.is_empty() {
            locales::message("screenshare.theShareWindowCouldNotStart", &[])
        } else {
            info.message
        };
        log::write(&format!("warn: {message}"));
        return OpenProjectorResult {
            ok: false,
            hwnd: 0,
            opened: false,
            message,
        };
    }
    share_window::apply_theme(settings);
    OpenProjectorResult {
        ok: true,
        hwnd: info.hwnd,
        opened: info.started,
        message: String::new(),
    }
}

fn parked_rect_to_json(r: &ParkedRect) -> Value {
    json!({
        "x": r.x,
        "y": r.y,
        "width": r.width,
        "height": r.height,
        "edge": r.edge,
        "visible_pixels": r.visible_pixels,
    })
}

fn inspect_rect_to_json(r: &InspectRect) -> Value {
    json!({ "x": r.x, "y": r.y, "width": r.width, "height": r.height })
}

fn work_area_to_json(w: &MonitorWorkArea) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("ok".into(), json!(w.ok));
    obj.insert("index".into(), json!(w.index));
    obj.insert("count".into(), json!(w.count));
    obj.insert("source_index".into(), json!(w.source_index));
    obj.insert("left".into(), json!(w.left));
    obj.insert("top".into(), json!(w.top));
    obj.insert("right".into(), json!(w.right));
    obj.insert("bottom".into(), json!(w.bottom));
    obj.insert("bounds_left".into(), json!(w.bounds_left));
    obj.insert("bounds_top".into(), json!(w.bounds_top));
    obj.insert("bounds_right".into(), json!(w.bounds_right));
    obj.insert("bounds_bottom".into(), json!(w.bounds_bottom));
    obj.insert("bounds_width".into(), json!(w.bounds_width));
    obj.insert("bounds_height".into(), json!(w.bounds_height));
    if w.has_source_bounds {
        obj.insert("source_bounds_left".into(), json!(w.source_bounds_left));
        obj.insert("source_bounds_top".into(), json!(w.source_bounds_top));
        obj.insert("source_bounds_right".into(), json!(w.source_bounds_right));
        obj.insert("source_bounds_bottom".into(), json!(w.source_bounds_bottom));
        obj.insert("source_bounds_width".into(), json!(w.source_bounds_width));
        obj.insert("source_bounds_height".into(), json!(w.source_bounds_height));
    }
    let all_bounds: Vec<Value> = w
        .all_screen_bounds
        .iter()
        .map(|b| json!({ "left": b.left, "top": b.top, "right": b.right, "bottom": b.bottom }))
        .collect();
    obj.insert("all_screen_bounds".into(), Value::Array(all_bounds));
    Value::Object(obj)
}

fn repark_locked(settings: &Value, title_override: &str) -> Value {
    let mode = settings
        .get("discord_output_mode")
        .and_then(Value::as_str)
        .unwrap_or("");
    if mode != "projector" {
        return json!({
            "ok": false,
            "message": locales::message("screenshare.discordProjectorIsNotTheActive", &[]),
            "warnings": [],
        });
    }
    if !test_discord_screenshare_enabled(settings) {
        return json!({
            "ok": false,
            "message": locales::message("screenshare.discordScreenshareSupportIsDisabled", &[]),
            "warnings": [],
        });
    }
    if settings.get("discord_projector_enabled").and_then(Value::as_bool) != Some(true) {
        return json!({
            "ok": false,
            "message": locales::message("shell.sharePreviewOff", &[]),
            "warnings": [],
        });
    }

    keep_state().lock().unwrap_or_else(|e| e.into_inner()).parked_window = None;
    DISABLE_PENDING.store(false, Ordering::SeqCst);
    if projector_native::operation_pending() {
        return json!({
            "ok": false,
            "message": locales::message("screenshare.thePreviousProjectorWindowChangeIs", &[]),
        });
    }
    state().projector_inspect_mode.store(false, Ordering::Relaxed);

    let mut warnings: Vec<String> = Vec::new();
    let title = if title_override.trim().is_empty() {
        get_projector_share_title(Some(settings))
    } else {
        title_override.to_string()
    };
    let open = ensure_window(settings, &title);
    if !open.ok {
        warnings.push(open.message.clone());
        return json!({ "ok": false, "message": open.message, "warnings": warnings });
    }
    let mon_idx = settings
        .get("discord_projector_monitor_index")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let work_area = get_projector_monitor_work_area(mon_idx);
    if !work_area.ok {
        warnings.push(work_area.message.clone());
        return json!({ "ok": false, "message": work_area.message, "warnings": warnings });
    }
    let size = resolve_projector_window_size(settings, &work_area);
    if !size.ok {
        warnings.push(size.message.clone());
        return json!({ "ok": false, "message": size.message, "warnings": warnings });
    }
    let edge = settings
        .get("discord_projector_edge")
        .and_then(Value::as_str)
        .unwrap_or("");
    let vis_px = settings
        .get("discord_projector_visible_pixels")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let rect = match get_discord_projector_parked_rect(&work_area, size.width, size.height, edge, vis_px) {
        Ok(r) => r,
        Err(msg) => {
            warnings.push(msg.clone());
            return json!({ "ok": false, "message": msg, "warnings": warnings });
        }
    };

    log::write(&format!(
        "Parking Discord projector on the {} side, visible_pixels={}, window=({},{},{},{}), mode=hidden",
        rect.edge, rect.visible_pixels, rect.x, rect.y, rect.width, rect.height
    ));
    let already_placed = !open.opened
        && projector_native::is_projector_parked(
            open.hwnd, &title, rect.x, rect.y, rect.width, rect.height, true,
        );
    let parked = already_placed
        || projector_native::restore_resize_title_chrome_ghosted(
            open.hwnd, &title, rect.x, rect.y, rect.width, rect.height, true,
        );
    if !parked {
        let msg = locales::message("screenshare.theObsProjectorWindowChangeDid", &[]);
        log::write(&format!("warn: {msg}"));
        warnings.push(msg.clone());
        return json!({ "ok": false, "message": msg, "warnings": warnings });
    }

    if !projector_native::set_projector_taskbar_hidden(open.hwnd, true) {
        let msg = locales::message("screenshare.obsProjectorWindowWasMovedBut", &[]);
        warnings.push(msg.clone());
        log::write(&format!("warn: {msg}"));
    }

    keep_state().lock().unwrap_or_else(|e| e.into_inner()).parked_window = Some(ParkedWindow {
        hwnd: open.hwnd,
        title: title.clone(),
        rect: rect.clone(),
    });
    log::write("Discord projector ready");
    share_cover::apply(settings, open.opened);
    json!({
        "ok": true,
        "hwnd": open.hwnd,
        "opened": open.opened,
        "title": title,
        "rect": parked_rect_to_json(&rect),
        "monitor": work_area_to_json(&work_area),
        "size_source": size.source,
        "applied": ["Discord projector ready"],
        "warnings": warnings,
    })
}

pub fn repark(settings: Option<&Value>, title_override: &str) -> Value {
    let _proj = state().projector_lock.lock().unwrap_or_else(|e| e.into_inner());
    let owned = match settings {
        Some(s) => s.clone(),
        None => match crate::discord::read_settings_compat() {
            Ok(s) => s,
            Err(e) => return json!({ "ok": false, "message": e, "warnings": [] }),
        },
    };
    repark_locked(&owned, title_override)
}

pub fn inspect(settings: Option<&Value>, title_override: &str) -> Value {
    let _proj = state().projector_lock.lock().unwrap_or_else(|e| e.into_inner());
    let owned = match settings {
        Some(s) => s.clone(),
        None => match crate::discord::read_settings_compat() {
            Ok(s) => s,
            Err(e) => return json!({ "ok": false, "message": e, "warnings": [] }),
        },
    };
    let s = &owned;
    let mode = s.get("discord_output_mode").and_then(Value::as_str).unwrap_or("");
    if mode != "projector" {
        return json!({
            "ok": false,
            "message": locales::message("screenshare.discordProjectorIsNotTheActive", &[]),
            "warnings": [],
        });
    }
    if !test_discord_screenshare_enabled(s) {
        return json!({
            "ok": false,
            "message": locales::message("screenshare.discordScreenshareSupportIsDisabled", &[]),
            "warnings": [],
        });
    }
    if s.get("discord_projector_enabled").and_then(Value::as_bool) != Some(true) {
        return json!({
            "ok": false,
            "message": locales::message("shell.sharePreviewOff", &[]),
            "warnings": [],
        });
    }

    keep_state().lock().unwrap_or_else(|e| e.into_inner()).parked_window = None;
    DISABLE_PENDING.store(false, Ordering::SeqCst);
    if projector_native::operation_pending() {
        return json!({
            "ok": false,
            "message": locales::message("screenshare.thePreviousProjectorWindowChangeIs", &[]),
        });
    }

    let mut warnings: Vec<String> = Vec::new();
    let title = if title_override.trim().is_empty() {
        get_projector_share_title(Some(s))
    } else {
        title_override.to_string()
    };
    let open = ensure_window(s, &title);
    if !open.ok {
        warnings.push(open.message.clone());
        return json!({ "ok": false, "message": open.message, "warnings": warnings });
    }
    let mon_idx = s
        .get("discord_projector_monitor_index")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let work_area = get_projector_monitor_work_area(mon_idx);
    if !work_area.ok {
        warnings.push(work_area.message.clone());
        return json!({ "ok": false, "message": work_area.message, "warnings": warnings });
    }
    let size = resolve_projector_window_size(s, &work_area);
    if !size.ok {
        warnings.push(size.message.clone());
        return json!({ "ok": false, "message": size.message, "warnings": warnings });
    }
    let rect = match get_discord_projector_inspect_rect(&work_area, size.width, size.height) {
        Ok(r) => r,
        Err(msg) => {
            warnings.push(msg.clone());
            return json!({ "ok": false, "message": msg, "warnings": warnings });
        }
    };
    let moved = projector_native::restore_resize_title_and_chrome(
        open.hwnd, &title, rect.x, rect.y, rect.width, rect.height, false,
    );
    if !moved {
        let msg = locales::message("screenshare.obsProjectorWindowWasFoundBut", &[]);
        warnings.push(msg.clone());
        return json!({ "ok": false, "message": msg, "warnings": warnings });
    }
    let _ = projector_native::set_projector_taskbar_hidden(open.hwnd, false);
    state().projector_inspect_mode.store(true, Ordering::Relaxed);
    json!({
        "ok": true,
        "hwnd": open.hwnd,
        "opened": open.opened,
        "title": title,
        "rect": inspect_rect_to_json(&rect),
        "monitor": work_area_to_json(&work_area),
        "size_source": size.source,
        "applied": ["Projector shown for inspection"],
        "warnings": warnings,
    })
}

fn disable_locked(settings: &Value, title_override: &str) -> Value {
    keep_state().lock().unwrap_or_else(|e| e.into_inner()).parked_window = None;
    let mut warnings: Vec<String> = Vec::new();
    let title = if title_override.trim().is_empty() {
        get_projector_share_title(Some(settings))
    } else {
        title_override.to_string()
    };
    if projector_native::operation_pending() {
        DISABLE_PENDING.store(true, Ordering::SeqCst);
        return json!({
            "ok": false,
            "message": locales::message("screenshare.thePreviousProjectorWindowChangeIs", &[]),
        });
    }
    DISABLE_PENDING.store(false, Ordering::SeqCst);
    state().projector_inspect_mode.store(false, Ordering::Relaxed);
    if !share_window::any_running() {
        return json!({
            "ok": true,
            "title": title,
            "applied": ["Share preview already disabled"],
            "warnings": warnings,
        });
    }
    if share_window::quit(3000) {
        return json!({
            "ok": true,
            "title": title,
            "applied": ["Share preview disabled"],
            "warnings": warnings,
        });
    }
    let msg = locales::message("screenshare.theShareWindowDidNotClose", &[]);
    warnings.push(msg.clone());
    json!({
        "ok": false,
        "title": title,
        "message": msg,
        "warnings": warnings,
    })
}

pub fn disable(settings: Option<&Value>, title_override: &str) -> Value {
    let _proj = state().projector_lock.lock().unwrap_or_else(|e| e.into_inner());
    let owned = match settings {
        Some(s) => s.clone(),
        None => match crate::discord::read_settings_compat() {
            Ok(s) => s,
            Err(e) => return json!({ "ok": false, "message": e, "warnings": [] }),
        },
    };
    disable_locked(&owned, title_override)
}

pub fn stop_share_bridge() {
    for proc_entry in win32::list_processes() {
        if !proc_entry.exe_name.eq_ignore_ascii_case("OBSReplayKitShareBridge.exe") {
            continue;
        }
        // try closing any top-level window of this legacy bridge first, then terminate
        for hwnd in win32::enumerate_top_level_windows() {
            if win32::window_owner_pid(hwnd) == proc_entry.pid {
                let _ = win32::close_obs_window(hwnd, proc_entry.pid);
            }
        }
        if !win32::wait_for_process_exit(proc_entry.pid, 1500) {
            win32::force_terminate_and_wait(proc_entry.pid, 1000);
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AudioDeviceResult {
    pub ok: bool,
    pub message: String,
    pub id: String,
    pub source: String,
    pub name: String,
}

pub fn get_obs_stream_audio_render_device() -> AudioDeviceResult {
    match windows_env::find_share_cable() {
        Some((id, name)) => AudioDeviceResult {
            ok: true,
            message: String::new(),
            id,
            source: "obs_stream_audio".into(),
            name,
        },
        None => AudioDeviceResult {
            ok: false,
            message: locales::message("screenshare.obsStreamAudioPlaybackEndpointIs", &[]),
            ..Default::default()
        },
    }
}

pub fn clear_cable_mute() -> i32 {
    let cable = get_obs_stream_audio_render_device();
    if cable.ok {
        share_cable_mute::unmute_obs(&cable.id)
    } else {
        -1
    }
}

pub fn start_keep_alive() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("share-keep-alive".into())
        .spawn(|| {
            while !state().is_shutdown() {
                keep_alive_tick();
                std::thread::sleep(Duration::from_millis(50));
            }
        });
}

fn keep_alive_tick() {
    if STARTUP_STATE.load(Ordering::SeqCst) != 2 {
        start_at_startup();
        return;
    }
    keep_projector_alive();
}

fn keep_projector_alive() {
    if DISABLE_PENDING.load(Ordering::SeqCst) {
        if let Ok(pending_settings) = crate::discord::read_settings_compat() {
            let _proj = state().projector_lock.lock().unwrap_or_else(|e| e.into_inner());
            if DISABLE_PENDING.load(Ordering::SeqCst) {
                let _ = disable_locked(&pending_settings, "");
            }
        }
        return;
    }

    let now = Instant::now();
    let (should_run, left_its_place) = {
        let mut ks = keep_state().lock().unwrap_or_else(|e| e.into_inner());
        let interval_secs = if ks.failures > 1 {
            (KEEP_ALIVE_SECONDS * 2.0f64.powi(ks.failures - 1)).min(KEEP_ALIVE_MAX_BACKOFF_SECONDS)
        } else {
            KEEP_ALIVE_SECONDS
        };
        let parked_to_check = if !ks.early_park_used
            && ks.failures == 0
            && ks
                .parked_check_at
                .map(|t| now.duration_since(t).as_millis() >= PARKED_CHECK_MS)
                .unwrap_or(true)
        {
            ks.parked_check_at = Some(now);
            ks.parked_window.clone()
        } else {
            None
        };
        let due = ks
            .keep_alive_at
            .map(|t| now.duration_since(t).as_secs_f64() >= interval_secs)
            .unwrap_or(true);
        drop(ks);

        // perform Win32 GUI checks outside keep_state() mutex
        let mut left = false;
        if let Some(known) = parked_to_check {
            left = !projector_native::is_projector_parked(
                known.hwnd,
                &known.title,
                known.rect.x,
                known.rect.y,
                known.rect.width,
                known.rect.height,
                true,
            );
            if !left && projector_native::is_projector_below_normal_window(known.hwnd) {
                if projector_native::raise_projector_to_topmost(known.hwnd) {
                    log::write("Discord projector had dropped below normal windows; raised it back to topmost");
                } else {
                    log::write("warn: Discord projector dropped below normal windows and could not be raised back");
                }
            }
        }
        if !left && !due {
            (false, false)
        } else {
            let mut ks = keep_state().lock().unwrap_or_else(|e| e.into_inner());
            ks.early_park_used = left;
            ks.keep_alive_at = Some(now);
            (true, left)
        }
    };

    if !should_run {
        return;
    }

    log::write(if left_its_place {
        "Discord projector was minimized or moved; parking it again now"
    } else {
        "Discord projector keep-alive tick"
    });

    let settings = match crate::discord::read_settings_compat() {
        Ok(s) => s,
        Err(e) => {
            log::write(&format!("Discord projector keep-alive skipped: {e}"));
            return;
        }
    };

    let flags = crate::discord::get_share_preview_flags_compat();
    if flags.get("enabled").and_then(Value::as_bool) != Some(true) {
        if share_window::any_running() {
            log::write("A share window runs while share preview is off; ending it");
            let off = disable(Some(&settings), "");
            if off.get("ok").and_then(Value::as_bool) != Some(true) {
                let msg = off.get("message").and_then(Value::as_str).unwrap_or("");
                log::write(&format!("warn: {msg}"));
            }
        }
        return;
    }

    clear_cable_mute();
    if state().projector_inspect_mode.load(Ordering::Relaxed) {
        log::write("Discord projector keep-alive skipped: inspect mode active");
        return;
    }
    stop_share_bridge();
    let result = repark(Some(&settings), "");
    let mut ks = keep_state().lock().unwrap_or_else(|e| e.into_inner());
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        ks.failures += 1;
        let msg = result.get("message").and_then(Value::as_str).unwrap_or("");
        log::write(&format!(
            "warn: Discord projector keep-alive failed ({} in a row, next retry in up to {}s): {msg}",
            ks.failures, KEEP_ALIVE_MAX_BACKOFF_SECONDS as i32
        ));
    } else {
        ks.failures = 0;
    }
}

fn window_info_ready() -> bool {
    state().ipc_connected.load(Ordering::Relaxed)
        && state().obs_main_window_hwnd.load(Ordering::Relaxed) != 0
}

pub fn start_at_startup() {
    if state().is_shutdown() || STARTUP_STATE.load(Ordering::SeqCst) != 0 || !window_info_ready() {
        return;
    }
    if STARTUP_STATE
        .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("share-startup".into())
        .spawn(|| {
            let attempted = if !state().is_shutdown() {
                apply_startup()
            } else {
                false
            };
            if attempted {
                keep_state().lock().unwrap_or_else(|e| e.into_inner()).keep_alive_at = Some(Instant::now());
            }
            STARTUP_STATE.store(if attempted { 2 } else { 0 }, Ordering::SeqCst);
        });
}

fn apply_startup() -> bool {
    let _proj = state().projector_lock.lock().unwrap_or_else(|e| e.into_inner());
    if !window_info_ready() || projector_native::operation_pending() {
        return false;
    }
    if state().projector_inspect_mode.load(Ordering::Relaxed) {
        return true;
    }
    log::write("OBS window information is ready; applying Discord projector startup.");
    apply_startup_settings_locked();
    true
}

fn apply_startup_settings_locked() {
    let settings = match crate::discord::read_settings_compat() {
        Ok(s) => s,
        Err(e) => {
            log::write(&format!("Discord projector startup skipped: {e}"));
            return;
        }
    };
    let mode = settings
        .get("discord_output_mode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let enabled = settings
        .get("discord_projector_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if mode == "projector" && enabled {
        stop_share_bridge();
        log::write("Discord projector mode enabled");
        log::write("Skipping OBS Virtual Camera for Discord output");
        let result = repark_locked(&settings, "");
        if result.get("ok").and_then(Value::as_bool) != Some(true) {
            let msg = result.get("message").and_then(Value::as_str).unwrap_or("");
            log::write(&format!("warn: Discord projector startup failed: {msg}"));
        }
    } else if mode == "projector" {
        stop_share_bridge();
        let result = disable_locked(&settings, "");
        if result.get("ok").and_then(Value::as_bool) != Some(true) {
            let msg = result.get("message").and_then(Value::as_str).unwrap_or("");
            log::write(&format!("warn: Discord projector disable failed: {msg}"));
        }
    } else if mode == "virtual_camera_legacy" {
        stop_share_bridge();
        log::write("warn: Virtual Camera is legacy/deprecated for Discord output.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parked_rect_places_corner_pixel_on_single_monitor() {
        let wa = MonitorWorkArea {
            ok: true,
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
            bounds_left: 0,
            bounds_top: 0,
            bounds_right: 1920,
            bounds_bottom: 1080,
            bounds_width: 1920,
            bounds_height: 1080,
            has_source_bounds: true,
            source_bounds_left: 0,
            source_bounds_top: 0,
            source_bounds_right: 1920,
            source_bounds_bottom: 1080,
            source_bounds_width: 1920,
            source_bounds_height: 1080,
            all_screen_bounds: vec![ScreenBounds {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }],
            ..Default::default()
        };
        let r = get_discord_projector_parked_rect(&wa, 1920, 1080, "bottom", 1).unwrap();
        assert_eq!(r.x, 1919);
        assert_eq!(r.y, 1079);
        assert_eq!(r.visible_pixels, 1);
        assert_eq!(r.edge, "bottom");
    }

    #[test]
    fn inspect_rect_centers_16_9_inside_work_area() {
        let wa = MonitorWorkArea {
            ok: true,
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
            ..Default::default()
        };
        let r = get_discord_projector_inspect_rect(&wa, 1920, 1080).unwrap();
        assert!(r.width <= 1383 && r.height <= 749);
        assert!(((r.width as f64 / r.height as f64) - 16.0 / 9.0).abs() < 0.02);
        assert!(r.x > 0 && r.y > 0);
    }
}
