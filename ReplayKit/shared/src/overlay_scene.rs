// the overlay and scene rules both the installer and the helper write into the obs scene collection: the managed names and uuids, the overlay clamps and geometry, rotation, input overlay layout, and the json of the managed filters and sources. each side still reads its own inputs and passes plain values in.
use crate::values::{
    DEFAULT_OVERLAY_COLOR_ADD, DEFAULT_OVERLAY_COLOR_MULTIPLY, LIMIT_MOTION_BLUR_STRENGTH_MAX,
    LIMIT_MOTION_BLUR_STRENGTH_MIN, LIMIT_OVERLAY_HUE_SHIFT_MAX, LIMIT_OVERLAY_HUE_SHIFT_MIN,
    LIMIT_OVERLAY_OPACITY_MAX, LIMIT_OVERLAY_OPACITY_MIN, LIMIT_OVERLAY_SCALE_MAX,
    LIMIT_OVERLAY_SCALE_MIN, OVERLAY_SCENE_BONGO_SOURCE_NAME,
    OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME, OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT,
    OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH, OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME,
    OVERLAY_SCENE_INPUT_OVERLAY_GROUP_REF_HEIGHT, OVERLAY_SCENE_MOUSE_SOURCE_NAME,
    OVERLAY_SCENE_WASD_SOURCE_NAME, OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
};
use serde_json::{Map, Value, json};

// the stand-in copies older releases parked beside the bongo cat while its style switched, which the installer and the helper both clear out
pub const BONGO_INACTIVE_SOURCE_NAME: &str = "Bongo Cat Overlay (Inactive)";
pub const BONGO_SWITCHING_SOURCE_NAME: &str = "Bongo Cat Overlay (Switching)";
// the bongo cat is sized against a 1080 high content area, the input overlay group against a 1440 high one, and the input overlay keeps a 15 px left and 16 px bottom margin at 1080
const BONGO_REF_HEIGHT: f64 = 1080.0;
const BONGO_SCALE_X: f64 = 0.4892578125;
const BONGO_SCALE_Y: f64 = 0.48828125;
const CORNER_REF_HEIGHT: f64 = 1080.0;
const CORNER_LEFT: f64 = 15.0;
const CORNER_BOTTOM: f64 = 16.0;

// the fixed uuid of the managed opacity filter on each overlay source
pub fn opacity_filter_uuid(source_name: &str) -> Option<&'static str> {
    if source_name == OVERLAY_SCENE_WASD_SOURCE_NAME {
        Some("a65fb4f0-a894-463e-9b9b-f0a9d5fb4fa1")
    } else if source_name == OVERLAY_SCENE_MOUSE_SOURCE_NAME {
        Some("c097fe72-641f-4da5-94f6-71f7c6353f9f")
    } else if source_name == OVERLAY_SCENE_BONGO_SOURCE_NAME {
        Some("4ecb70c4-e8f0-4207-a2cc-0307ff771722")
    } else {
        None
    }
}

// the fixed uuid of the managed motion blur filter on each capture source
pub fn motion_blur_filter_uuid(source_name: &str) -> Option<&'static str> {
    if source_name == OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME {
        Some("e371efc8-8c99-44cb-95e7-94381d9c9e41")
    } else if source_name == OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME {
        Some("26bc5a11-5315-4390-b028-f77667c7fda3")
    } else if source_name == OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME {
        Some("9b73d6cb-b65e-44a1-895f-4e2f326a8d77")
    } else {
        None
    }
}

pub fn opacity(percent: i32) -> i32 {
    percent.clamp(LIMIT_OVERLAY_OPACITY_MIN, LIMIT_OVERLAY_OPACITY_MAX)
}

pub fn hue_shift(degrees: f64) -> f64 {
    degrees.clamp(LIMIT_OVERLAY_HUE_SHIFT_MIN, LIMIT_OVERLAY_HUE_SHIFT_MAX)
}

pub fn scale_factor(percent: i32) -> f64 {
    percent.clamp(LIMIT_OVERLAY_SCALE_MIN, LIMIT_OVERLAY_SCALE_MAX) as f64 / 100.0
}

pub fn motion_blur_strength(strength: f64) -> f64 {
    strength.clamp(LIMIT_MOTION_BLUR_STRENGTH_MIN, LIMIT_MOTION_BLUR_STRENGTH_MAX)
}

// a #rrggbb colour in lower case, or the fallback for anything else
pub fn hex_color(raw: &str, fallback: &str) -> String {
    let v = raw.trim().to_ascii_lowercase();
    if v.len() == 7 && v.starts_with('#') && v[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        v
    } else {
        fallback.to_string()
    }
}

// obs keeps a colour as 0xBBGGRR
pub fn color_value(hex: &str, fallback: &str) -> i32 {
    let h = hex_color(hex, fallback);
    let r = i32::from_str_radix(&h[1..3], 16).unwrap_or(0);
    let g = i32::from_str_radix(&h[3..5], 16).unwrap_or(0);
    let b = i32::from_str_radix(&h[5..7], 16).unwrap_or(0);
    r | (g << 8) | (b << 16)
}

// takes the already clamped and normalized values
pub fn has_color_adjustments(hue: f64, multiply: &str, add: &str) -> bool {
    hue.abs() >= 0.001 || multiply != DEFAULT_OVERLAY_COLOR_MULTIPLY || add != DEFAULT_OVERLAY_COLOR_ADD
}

#[derive(Clone, Copy, Debug)]
pub struct ContentRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub canvas_width: f64,
    pub canvas_height: f64,
    pub source_width: f64,
    pub source_height: f64,
}

// where the capture shows inside the canvas, letterboxed to its own aspect; a missing canvas counts as 1920x1080 and a missing capture size as the canvas
pub fn content(mut canvas_w: f64, mut canvas_h: f64, source_w: f64, source_h: f64) -> ContentRect {
    if canvas_w <= 0.0 || canvas_h <= 0.0 {
        canvas_w = OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH as f64;
        canvas_h = OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT as f64;
    }
    let sw = if source_w > 0.0 { source_w } else { canvas_w };
    let sh = if source_h > 0.0 { source_h } else { canvas_h };
    let mut scale = (canvas_w / sw).min(canvas_h / sh);
    if scale <= 0.0 {
        scale = 1.0;
    }
    let width = sw * scale;
    let height = sh * scale;
    ContentRect {
        x: (canvas_w - width) / 2.0,
        y: (canvas_h - height) / 2.0,
        width,
        height,
        scale,
        canvas_width: canvas_w,
        canvas_height: canvas_h,
        source_width: sw,
        source_height: sh,
    }
}

// the bottom-left corner of the content area inside the input overlay margin, never off the canvas
pub fn input_overlay_corner(c: ContentRect, source_h: f64, scale_y: f64) -> (f64, f64) {
    let ref_scale = c.height / CORNER_REF_HEIGHT;
    let x = (c.x + CORNER_LEFT * ref_scale).max(0.0);
    let y = (c.y + c.height - source_h * scale_y - CORNER_BOTTOM * ref_scale).max(0.0);
    (x, y)
}

// the bottom-left corner of the content area, never off the canvas
pub fn bottom_left_corner(c: ContentRect, source_h: f64, scale_y: f64) -> (f64, f64) {
    let x = c.x.max(0.0);
    let y = (c.y + c.height - source_h * scale_y).max(0.0);
    (x, y)
}

pub fn input_overlay_group_scale(c: ContentRect, factor: f64) -> f64 {
    c.height / OVERLAY_SCENE_INPUT_OVERLAY_GROUP_REF_HEIGHT * factor
}

pub fn bongo_scale(c: ContentRect, factor: f64) -> (f64, f64) {
    let ratio = c.height / BONGO_REF_HEIGHT * factor;
    (BONGO_SCALE_X * ratio, BONGO_SCALE_Y * ratio)
}

// the settings of the managed colour filter; filters made before color_filter_v2 keep opacity as a percent and only one colour
pub fn opacity_filter_settings(
    opacity_percent: i32,
    hue: f64,
    multiply: i32,
    add: i32,
    legacy_percent: bool,
) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("hue_shift".into(), json!(hue));
    if legacy_percent {
        m.insert("opacity".into(), json!(opacity(opacity_percent)));
        m.insert("color".into(), json!(multiply));
    } else {
        m.insert("opacity".into(), json!((opacity_percent as f64 / 100.0).clamp(0.0, 1.0)));
        m.insert("color_multiply".into(), json!(multiply));
        m.insert("color_add".into(), json!(add));
    }
    m
}

pub fn motion_blur_filter_settings(shader_path: &str, strength: f64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("from_file".into(), json!(true));
    m.insert("shader_file_name".into(), json!(shader_path));
    m.insert("override_entire_effect".into(), json!(false));
    m.insert("strength".into(), json!(motion_blur_strength(strength)));
    m
}

// the fields obs saves for every source and filter, in the order obs writes them; settings goes right after the ids when given, and a caller that keeps an existing settings object passes None and sets it itself
pub fn set_source_fields(
    source: &mut Map<String, Value>,
    name: &str,
    uuid: &str,
    kind: &str,
    versioned_kind: &str,
    settings: Option<Value>,
    enabled: bool,
) {
    source.insert("prev_ver".into(), json!(536936450));
    source.insert("name".into(), json!(name));
    source.insert("uuid".into(), json!(uuid));
    source.insert("id".into(), json!(kind));
    source.insert("versioned_id".into(), json!(versioned_kind));
    if let Some(s) = settings {
        source.insert("settings".into(), s);
    }
    source.insert("mixers".into(), json!(0));
    source.insert("sync".into(), json!(0));
    source.insert("flags".into(), json!(0));
    source.insert("volume".into(), json!(1.0));
    source.insert("balance".into(), json!(0.5));
    source.insert("enabled".into(), json!(enabled));
    source.insert("muted".into(), json!(false));
    source.insert("push-to-mute".into(), json!(false));
    source.insert("push-to-mute-delay".into(), json!(0));
    source.insert("push-to-talk".into(), json!(false));
    source.insert("push-to-talk-delay".into(), json!(0));
    source.insert("hotkeys".into(), json!({}));
    source.insert("deinterlace_mode".into(), json!(0));
    source.insert("deinterlace_field_order".into(), json!(0));
    source.insert("monitoring_type".into(), json!(0));
    source.insert("monitoring_enabled".into(), json!(false));
    source.insert("private_settings".into(), json!({}));
}

// overlay rotation math (around the bounding center, accounting for OBS alignment and scale sign)
fn num(transform: &Map<String, Value>, key: &str, fallback: f64) -> f64 {
    let v = transform.get(key).and_then(Value::as_f64).unwrap_or(fallback);
    if v.is_finite() { v } else { fallback }
}

fn sign_i(v: f64) -> f64 {
    if v > 0.0 {
        1.0
    } else if v < 0.0 {
        -1.0
    } else {
        0.0
    }
}

fn size_of(transform: &Map<String, Value>, source_w: f64, source_h: f64) -> (f64, f64) {
    let mut w = num(transform, "width", 0.0).abs();
    let mut h = num(transform, "height", 0.0).abs();
    if w == 0.0 {
        w = num(transform, "sourceWidth", source_w) * num(transform, "scaleX", 1.0).abs();
    }
    if h == 0.0 {
        h = num(transform, "sourceHeight", source_h) * num(transform, "scaleY", 1.0).abs();
    }
    (w, h)
}

fn offset_of(transform: &Map<String, Value>, w: f64, h: f64, sx: f64, sy: f64, angle: f64) -> (f64, f64) {
    let alignment = transform.get("alignment").and_then(Value::as_i64).unwrap_or(5);
    let x = if (alignment & 1) != 0 {
        0.5
    } else if (alignment & 2) != 0 {
        -0.5
    } else {
        0.0
    } * w
        * sign_i(sx);
    let y = if (alignment & 4) != 0 {
        0.5
    } else if (alignment & 8) != 0 {
        -0.5
    } else {
        0.0
    } * h
        * sign_i(sy);
    let rad = angle * std::f64::consts::PI / 180.0;
    (x * rad.cos() - y * rad.sin(), x * rad.sin() + y * rad.cos())
}

pub fn rotation_rectangle(transform: &Map<String, Value>, source_w: f64, source_h: f64) -> (f64, f64, f64, f64) {
    let (w, h) = size_of(transform, source_w, source_h);
    let (ox, oy) = offset_of(
        transform,
        w,
        h,
        num(transform, "scaleX", 1.0),
        num(transform, "scaleY", 1.0),
        num(transform, "rotation", 0.0),
    );
    (
        num(transform, "positionX", 0.0) + ox - w / 2.0,
        num(transform, "positionY", 0.0) + oy - h / 2.0,
        w,
        h,
    )
}

#[allow(clippy::too_many_arguments)]
fn place_transform(
    transform: &Map<String, Value>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    sx: f64,
    sy: f64,
    angle: f64,
) -> Map<String, Value> {
    let (ox, oy) = offset_of(transform, w, h, sx, sy, angle);
    let mut m = Map::new();
    m.insert("positionX".into(), json!(x + w / 2.0 - ox));
    m.insert("positionY".into(), json!(y + h / 2.0 - oy));
    m.insert("scaleX".into(), json!(sx));
    m.insert("scaleY".into(), json!(sy));
    m.insert("rotation".into(), json!(angle));
    m
}

pub fn rotate_transform(transform: &Map<String, Value>, angle: f64, source_w: f64, source_h: f64) -> Map<String, Value> {
    let (x, y, w, h) = rotation_rectangle(transform, source_w, source_h);
    place_transform(transform, x, y, w, h, num(transform, "scaleX", 1.0), num(transform, "scaleY", 1.0), angle)
}

pub fn mirror_transform(transform: &Map<String, Value>, source_w: f64, source_h: f64) -> Map<String, Value> {
    let (x, y, w, h) = rotation_rectangle(transform, source_w, source_h);
    place_transform(
        transform,
        x,
        y,
        w,
        h,
        -num(transform, "scaleX", 1.0),
        num(transform, "scaleY", 1.0),
        num(transform, "rotation", 0.0),
    )
}

pub fn resize_transform(transform: &Map<String, Value>, ratio: f64, left: f64, top: f64) -> Map<String, Value> {
    let (w, h) = size_of(transform, 0.0, 0.0);
    place_transform(
        transform,
        left,
        top,
        w * ratio,
        h * ratio,
        num(transform, "scaleX", 1.0) * ratio,
        num(transform, "scaleY", 1.0) * ratio,
        num(transform, "rotation", 0.0),
    )
}

// the keyboard and mouse layouts of the wasd overlay and where the two sit in their group, for the helper that saves and draws them and the installer that writes them into the scene; obs sizes a group to what it holds, so the group is as big as the two side by side, fitted into the 628x292 box the first wasd and mouse filled
pub const DEFAULT_KEYBOARD: &str = "wasd-minimal";
pub const DEFAULT_MOUSE: &str = "buttons";
pub const CUSTOM_LAYOUT: &str = "custom";
pub const GROUP_WIDTH: f64 = 628.0;
pub const GROUP_HEIGHT: f64 = 292.0;
// the space between the keyboard and the mouse, the one the first group had
pub const GAP: f64 = 11.0;
// the size of the first wasd keyboard and mouse, for a member whose layout cannot be read
pub const DEFAULT_KEYBOARD_WIDTH: f64 = 568.0;
pub const DEFAULT_KEYBOARD_HEIGHT: f64 = 394.0;
pub const DEFAULT_MOUSE_WIDTH: f64 = 285.0;
pub const DEFAULT_MOUSE_HEIGHT: f64 = 421.0;
// the custom keyboard the helper writes into the obs-replayKit folder and the sheet of its keys; the number changes whenever the drawing does
pub const CUSTOM_FILE: &str = "input-overlay-custom.json";
pub const CUSTOM_SHEET_FILE: &str = "input-overlay-custom-keys-2.png";

#[derive(Clone, Copy, Debug)]
pub struct LayoutDef {
    pub id: &'static str,
    pub json: Option<&'static str>,
    pub sheet: Option<&'static str>,
}

// the json and sheet paths are relative to the input-overlay-presets folder; the names the pages show are messages of the helper
pub const KEYBOARDS: &[LayoutDef] = &[
    LayoutDef { id: "wasd-minimal", json: Some("wasd/wasd-minimal.json"), sheet: Some("wasd/wasd.png") },
    LayoutDef { id: "wasd-full", json: Some("wasd/wasd-full.json"), sheet: Some("wasd/wasd.png") },
    LayoutDef { id: "wasd-valorant", json: Some("wasd/wasd-valorant.json"), sheet: Some("wasd/wasd.png") },
    LayoutDef { id: "wasd-valorant-micro", json: Some("wasd/wasd-valorant-micro.json"), sheet: Some("wasd/wasd.png") },
    LayoutDef {
        id: "wasd-numbers",
        json: Some("wasd-extended-numeric/wasd-extended-numeric.json"),
        sheet: Some("wasd-extended-numeric/wasd-extended-numeric.png"),
    },
    LayoutDef {
        id: "wasd-numbers-small",
        json: Some("wasd-extended-numeric/wasd-extended-numeric-min.json"),
        sheet: Some("wasd/wasd.png"),
    },
    LayoutDef { id: CUSTOM_LAYOUT, json: None, sheet: None },
];

pub const MICE: &[LayoutDef] = &[
    LayoutDef { id: "buttons", json: Some("mouse/mouse-no-movement.json"), sheet: Some("mouse/mouse.png") },
    LayoutDef { id: "off", json: None, sheet: None },
];

pub fn find_keyboard(id: &str) -> LayoutDef {
    KEYBOARDS.iter().copied().find(|l| l.id == id).unwrap_or(KEYBOARDS[0])
}

pub fn find_mouse(id: &str) -> LayoutDef {
    MICE.iter().copied().find(|l| l.id == id).unwrap_or(MICE[0])
}

#[derive(Clone, Debug)]
pub struct PickedLayout {
    pub json: String,
    pub sheet: String,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Fit {
    pub x: f64,
    pub y: f64,
    pub scale: f64,
}

// the files of a layout with the size input-overlay gives its source, the overlay size its json names; None when the sheet is missing or the json has no size. read_text and exists say where the files are, the installed folder for the helper and the bundled zip for the installer
pub fn pick_layout<R, E>(json: Option<&str>, sheet: Option<&str>, read_text: R, exists: E) -> Option<PickedLayout>
where
    R: FnOnce(&str) -> Option<String>,
    E: FnOnce(&str) -> bool,
{
    let (json, sheet) = (json?, sheet?);
    if !exists(sheet) {
        return None;
    }
    let text = read_text(json)?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let width = parsed.get("overlay_width").and_then(Value::as_f64).unwrap_or(0.0);
    let height = parsed.get("overlay_height").and_then(Value::as_f64).unwrap_or(0.0);
    if width > 0.0 && height > 0.0 {
        Some(PickedLayout {
            json: json.to_string(),
            sheet: sheet.to_string(),
            width,
            height,
        })
    } else {
        None
    }
}

// the keyboard and the mouse at one height side by side, as tall as the box lets both fit; the mouse is None when it is off, and width x height is the group they make
pub fn place_input_overlay(
    keyboard: Option<&PickedLayout>,
    mouse: Option<&PickedLayout>,
) -> (Fit, Option<Fit>, f64, f64) {
    let kw = keyboard.map(|k| k.width).unwrap_or(DEFAULT_KEYBOARD_WIDTH);
    let kh = keyboard.map(|k| k.height).unwrap_or(DEFAULT_KEYBOARD_HEIGHT);
    let across = kw / kh + mouse.map(|m| m.width / m.height).unwrap_or(0.0);
    let height = GROUP_HEIGHT.min((GROUP_WIDTH - if mouse.is_some() { GAP } else { 0.0 }) / across);
    let keys = Fit { x: 0.0, y: 0.0, scale: height / kh };
    let pointer = mouse.map(|m| Fit {
        x: kw * height / kh + GAP,
        y: 0.0,
        scale: height / m.height,
    });
    let width = kw * height / kh + mouse.map(|m| GAP + m.width * height / m.height).unwrap_or(0.0);
    (keys, pointer, width, height)
}
