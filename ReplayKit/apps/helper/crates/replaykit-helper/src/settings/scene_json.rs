// scene collection file half of settings: overlay geometry, Bongo Cat key codes, scene collection
// path resolution, source/item JSON builders, and motion blur / overlay opacity filters
use crate::locales;
use crate::obs_request;
use crate::settings::{input_overlay_layouts, obs_user_ini, schema};
use crate::shared::overlay_scene::{
    self, ContentRect, DEFAULT_KEYBOARD_HEIGHT, DEFAULT_KEYBOARD_WIDTH, DEFAULT_MOUSE_HEIGHT,
    DEFAULT_MOUSE_WIDTH, Fit, PickedLayout,
};
use crate::shared_values::*;
use crate::state::constants;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub fn overlay_opacity_value(settings: Option<&Value>) -> i32 {
    let v = settings
        .and_then(|s| s.get("overlayOpacity"))
        .and_then(Value::as_i64)
        .map(|n| n as i32)
        .unwrap_or(DEFAULT_OVERLAY_OPACITY);
    overlay_scene::opacity(v)
}

pub fn overlay_hue_shift_value(settings: Option<&Value>) -> f64 {
    let v = settings
        .and_then(|s| s.get("overlayHueShift"))
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .unwrap_or(DEFAULT_OVERLAY_HUE_SHIFT as f64);
    overlay_scene::hue_shift(v)
}

pub fn overlay_hex_color(settings: Option<&Value>, key: &str, default_val: &str) -> String {
    let raw = settings
        .and_then(|s| s.get(key))
        .and_then(Value::as_str)
        .unwrap_or(default_val);
    overlay_scene::hex_color(raw, default_val)
}

pub fn has_overlay_color_adjustments(settings: Option<&Value>) -> bool {
    overlay_scene::has_color_adjustments(
        overlay_hue_shift_value(settings),
        &overlay_hex_color(settings, "overlayColorMultiply", DEFAULT_OVERLAY_COLOR_MULTIPLY),
        &overlay_hex_color(settings, "overlayColorAdd", DEFAULT_OVERLAY_COLOR_ADD),
    )
}

pub fn overlay_scale_factor(settings: Option<&Value>) -> f64 {
    let v = settings
        .and_then(|s| s.get("overlayScale"))
        .and_then(Value::as_i64)
        .map(|n| n as i32)
        .unwrap_or(DEFAULT_OVERLAY_SCALE);
    overlay_scene::scale_factor(v)
}

pub fn overlay_content(preset: &Value) -> ContentRect {
    let cw = preset
        .get("video")
        .and_then(|v| v.get("baseWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ch = preset
        .get("video")
        .and_then(|v| v.get("baseHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let sw = schema::get_double_value(preset.get("source"), "width", 0.0);
    let sh = schema::get_double_value(preset.get("source"), "height", 0.0);
    overlay_scene::content(cw, ch, sw, sh)
}

pub fn apply_overlay_position_override(
    transform: &mut Map<String, Value>,
    preset: &Value,
    settings: Option<&Value>,
    style: &str,
) {
    let Some(at) = settings
        .and_then(|s| s.get("overlayPosition"))
        .and_then(|m| m.get(style))
        .and_then(Value::as_object)
    else {
        return;
    };
    let (Some(x), Some(y)) = (
        at.get("x").and_then(Value::as_f64),
        at.get("y").and_then(Value::as_f64),
    ) else {
        return;
    };
    let c = overlay_content(preset);
    if c.canvas_width <= 0.0 || c.canvas_height <= 0.0 {
        return;
    }
    transform.insert("positionX".into(), json!(x * c.canvas_width));
    transform.insert("positionY".into(), json!(y * c.canvas_height));
}

pub fn overlay_flip_horizontal(settings: Option<&Value>) -> bool {
    settings
        .and_then(|s| s.get("overlayFlipH"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn apply_overlay_flip_h(
    transform: &mut Map<String, Value>,
    source_width: f64,
    settings: Option<&Value>,
) {
    if !overlay_flip_horizontal(settings) {
        return;
    }
    let sx = transform.get("scaleX").and_then(Value::as_f64).unwrap_or(1.0);
    let px = transform.get("positionX").and_then(Value::as_f64).unwrap_or(0.0);
    transform.insert("positionX".into(), json!(px + source_width * sx.abs()));
    transform.insert("scaleX".into(), json!(-sx));
}

pub fn input_overlay_group_transform(
    preset: &Value,
    settings: Option<&Value>,
) -> Map<String, Value> {
    let content = overlay_content(preset);
    let scale = overlay_scene::input_overlay_group_scale(content, overlay_scale_factor(settings));
    let (group_w, group_h) = input_overlay_layouts::group_size(settings);
    let (px, py) = overlay_scene::input_overlay_corner(content, group_h, scale);
    let mut transform = Map::new();
    transform.insert("positionX".into(), json!(px));
    transform.insert("positionY".into(), json!(py));
    transform.insert("scaleX".into(), json!(scale));
    transform.insert("scaleY".into(), json!(scale));
    transform.insert("rotation".into(), json!(0.0));
    transform.insert("alignment".into(), json!(5));
    transform.insert("boundsType".into(), json!("OBS_BOUNDS_NONE"));
    transform.insert("boundsAlignment".into(), json!(0));
    transform.insert("cropToBounds".into(), json!(false));
    apply_overlay_position_override(&mut transform, preset, settings, "input_overlay");
    apply_overlay_flip_h(&mut transform, group_w, settings);
    let angle = settings
        .and_then(|s| s.get("overlayRotation"))
        .and_then(Value::as_i64)
        .unwrap_or(0) as f64;
    let rotated = overlay_scene::rotate_transform(&transform, angle, group_w, group_h);
    for (k, v) in rotated {
        transform.insert(k, v);
    }
    transform
}

pub fn input_overlay_member_fit(name: &str, settings: Option<&Value>) -> Fit {
    let kb = input_overlay_layouts::keyboard(settings);
    let ms = input_overlay_layouts::mouse(settings);
    let (keys, pointer, _, _) = overlay_scene::place_input_overlay(kb.as_ref(), ms.as_ref());
    if name != OVERLAY_SCENE_MOUSE_SOURCE_NAME {
        return keys;
    }
    pointer.unwrap_or(Fit {
        x: 0.0,
        y: 0.0,
        scale: 0.001,
    })
}

pub fn input_overlay_mouse_shown(settings: Option<&Value>) -> bool {
    let id = settings
        .and_then(|s| s.get("inputOverlayMouse"))
        .and_then(Value::as_str)
        .unwrap_or("");
    overlay_scene::find_mouse(id).json.is_some()
}

pub fn input_overlay_member_files(name: &str, settings: Option<&Value>) -> Option<PickedLayout> {
    if name != OVERLAY_SCENE_MOUSE_SOURCE_NAME {
        return input_overlay_layouts::keyboard(settings);
    }
    input_overlay_layouts::mouse(settings).or_else(|| {
        let def = json!({ "inputOverlayMouse": overlay_scene::DEFAULT_MOUSE });
        input_overlay_layouts::mouse(Some(&def))
    })
}

pub fn input_overlay_transform(
    name: &str,
    preset: &Value,
    settings: Option<&Value>,
) -> Map<String, Value> {
    let content = overlay_content(preset);
    let scale = overlay_scene::input_overlay_group_scale(content, overlay_scale_factor(settings));
    let (_, group_h) = input_overlay_layouts::group_size(settings);
    let (px, py) = overlay_scene::input_overlay_corner(content, group_h, scale);
    let fit = input_overlay_member_fit(name, settings);
    let mut m = Map::new();
    m.insert("positionX".into(), json!(px + fit.x * scale));
    m.insert("positionY".into(), json!(py + fit.y * scale));
    m.insert("scaleX".into(), json!(fit.scale * scale));
    m.insert("scaleY".into(), json!(fit.scale * scale));
    m.insert("rotation".into(), json!(0.0));
    m.insert("alignment".into(), json!(5));
    m.insert("boundsType".into(), json!("OBS_BOUNDS_NONE"));
    m.insert("boundsAlignment".into(), json!(0));
    m.insert("cropToBounds".into(), json!(false));
    m
}

pub fn bongo_transform(preset: &Value, settings: Option<&Value>) -> Map<String, Value> {
    let content = overlay_content(preset);
    let (sx, sy) = overlay_scene::bongo_scale(content, overlay_scale_factor(settings));
    let (px, py) =
        overlay_scene::bottom_left_corner(content, OVERLAY_SCENE_BONGO_SOURCE_HEIGHT, sy);
    let mut transform = Map::new();
    transform.insert("positionX".into(), json!(px));
    transform.insert("positionY".into(), json!(py));
    transform.insert("scaleX".into(), json!(sx));
    transform.insert("scaleY".into(), json!(sy));
    transform.insert("rotation".into(), json!(0.0));
    transform.insert("alignment".into(), json!(5));
    transform.insert("boundsType".into(), json!("OBS_BOUNDS_NONE"));
    transform.insert("boundsAlignment".into(), json!(0));
    transform.insert("cropToBounds".into(), json!(false));
    apply_overlay_position_override(&mut transform, preset, settings, "bongo_cat");
    apply_overlay_flip_h(&mut transform, OVERLAY_SCENE_BONGO_SOURCE_WIDTH, settings);
    let angle = settings
        .and_then(|s| s.get("overlayRotation"))
        .and_then(Value::as_i64)
        .unwrap_or(0) as f64;
    let rotated = overlay_scene::rotate_transform(
        &transform,
        angle,
        OVERLAY_SCENE_BONGO_SOURCE_WIDTH,
        OVERLAY_SCENE_BONGO_SOURCE_HEIGHT,
    );
    for (k, v) in rotated {
        transform.insert(k, v);
    }
    transform
}

pub fn main_capture_transform(name: &str, preset: &Value) -> Map<String, Value> {
    let mut cw = preset
        .get("video")
        .and_then(|v| v.get("baseWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mut ch = preset
        .get("video")
        .and_then(|v| v.get("baseHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if cw <= 0.0 || ch <= 0.0 {
        cw = OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH as f64;
        ch = OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT as f64;
    }
    let mut m = Map::new();
    if name == OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME {
        let mut sw = cw;
        let mut sh = ch;
        if let Some(src) = preset.get("source") {
            let v_w = src.get("width").and_then(Value::as_f64).unwrap_or(0.0);
            let v_h = src.get("height").and_then(Value::as_f64).unwrap_or(0.0);
            if v_w > 0.0 {
                sw = v_w;
            }
            if v_h > 0.0 {
                sh = v_h;
            }
        }
        let scale = (cw / sw).min(ch / sh);
        let scaled_w = sw * scale;
        let scaled_h = sh * scale;
        m.insert("positionX".into(), json!((cw - scaled_w) / 2.0));
        m.insert("positionY".into(), json!((ch - scaled_h) / 2.0));
        m.insert("scaleX".into(), json!(scale));
        m.insert("scaleY".into(), json!(scale));
        m.insert("rotation".into(), json!(0.0));
        m.insert("alignment".into(), json!(5));
        m.insert("boundsType".into(), json!("OBS_BOUNDS_NONE"));
        m.insert("boundsAlignment".into(), json!(0));
        m.insert("cropToBounds".into(), json!(false));
        m.insert("sourceWidth".into(), json!(sw));
        m.insert("sourceHeight".into(), json!(sh));
        return m;
    }
    m.insert("positionX".into(), json!(0.0));
    m.insert("positionY".into(), json!(0.0));
    m.insert("scaleX".into(), json!(1.0));
    m.insert("scaleY".into(), json!(1.0));
    m.insert("rotation".into(), json!(0.0));
    m.insert("alignment".into(), json!(5));
    m.insert("boundsType".into(), json!("OBS_BOUNDS_SCALE_INNER"));
    m.insert("boundsWidth".into(), json!(cw));
    m.insert("boundsHeight".into(), json!(ch));
    m.insert("boundsAlignment".into(), json!(0));
    m.insert("cropToBounds".into(), json!(false));
    m.insert("sourceWidth".into(), json!(cw));
    m.insert("sourceHeight".into(), json!(ch));
    m
}

fn has_invalid_filename_chars(s: &str) -> bool {
    s.chars().any(|c| {
        (c as u32) < 32 || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    })
}

fn find_scene_collection_file(scenes_root: &Path, collection_name: &str) -> Option<String> {
    let entries = fs::read_dir(scenes_root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(&p) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(text.strip_prefix('\u{FEFF}').unwrap_or(&text)) else {
            continue;
        };
        let name = parsed
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            });
        if name == collection_name {
            return p.file_name().and_then(|s| s.to_str()).map(ToOwned::to_owned);
        }
    }
    None
}

pub fn get_scene_collection_path() -> Result<PathBuf, String> {
    let scenes_root = constants::obs_scenes_dir();
    let mut collection_name = "Untitled".to_string();
    let list = obs_request::invoke("GetSceneCollectionList", None, 3000);
    if list.ok
        && let Some(cur) = list
            .data
            .as_ref()
            .and_then(|d| d.get("currentSceneCollectionName"))
            .and_then(Value::as_str)
        && !cur.is_empty()
    {
        collection_name = cur.to_string();
    }
    if collection_name.trim().is_empty() {
        return Err(locales::message("settings.obsSceneCollectionNameIsInvalid", &[]));
    }

    let mut file_name: Option<String> = None;
    if obs_user_ini::read("Basic", "SceneCollection").as_deref() == Some(collection_name.as_str())
        && let Some(mut f) = obs_user_ini::read("Basic", "SceneCollectionFile")
        && !f.is_empty()
    {
        if !f.to_ascii_lowercase().ends_with(".json") {
            f.push_str(".json");
        }
        file_name = Some(f);
    }
    if file_name.as_deref().is_none_or(|f| {
        f.is_empty() || has_invalid_filename_chars(f) || !scenes_root.join(f).is_file()
    }) {
        file_name = find_scene_collection_file(&scenes_root, &collection_name);
    }
    let file_name = file_name.unwrap_or_else(|| {
        let safe: String = collection_name
            .chars()
            .map(|c| if c.is_whitespace() { '_' } else { c })
            .filter(|&c| c == '_' || c.is_alphanumeric())
            .collect();
        format!("{}.json", if safe.is_empty() { "characters_only" } else { &safe })
    });
    if has_invalid_filename_chars(&file_name) || file_name == "." || file_name == ".." {
        return Err(locales::message("settings.obsSceneCollectionPathResolvedOutside", &[]));
    }
    Ok(scenes_root.join(file_name))
}

// bongo key code map (KeyboardEvent.code -> Windows virtual key)
pub fn bongo_key_codes() -> &'static HashMap<String, i32> {
    static MAP: OnceLock<HashMap<String, i32>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::new();
        for c in b'A'..=b'Z' {
            m.insert(format!("Key{}", c as char), c as i32);
        }
        for c in b'0'..=b'9' {
            m.insert(format!("Digit{}", c as char), c as i32);
            m.insert(format!("Numpad{}", c as char), 0x60 + (c - b'0') as i32);
        }
        for i in 1..=12 {
            m.insert(format!("F{i}"), 0x6F + i);
        }
        for (k, v) in [
            ("Space", 0x20),
            ("Tab", 0x09),
            ("Enter", 0x0D),
            ("Backspace", 0x08),
            ("CapsLock", 0x14),
            ("Escape", 0x1B),
            ("ShiftLeft", 0xA0),
            ("ShiftRight", 0xA1),
            ("ControlLeft", 0xA2),
            ("ControlRight", 0xA3),
            ("AltLeft", 0xA4),
            ("AltRight", 0xA5),
            ("ArrowLeft", 0x25),
            ("ArrowUp", 0x26),
            ("ArrowRight", 0x27),
            ("ArrowDown", 0x28),
            ("Insert", 0x2D),
            ("Delete", 0x2E),
            ("Home", 0x24),
            ("End", 0x23),
            ("PageUp", 0x21),
            ("PageDown", 0x22),
            ("Semicolon", 0xBA),
            ("Equal", 0xBB),
            ("Comma", 0xBC),
            ("Minus", 0xBD),
            ("Period", 0xBE),
            ("Slash", 0xBF),
            ("Backquote", 0xC0),
            ("BracketLeft", 0xDB),
            ("Backslash", 0xDC),
            ("BracketRight", 0xDD),
            ("Quote", 0xDE),
            ("NumpadAdd", 0x6B),
            ("NumpadSubtract", 0x6D),
            ("NumpadMultiply", 0x6A),
            ("NumpadDivide", 0x6F),
            ("NumpadDecimal", 0x6E),
            ("NumpadEnter", 0x0D),
        ] {
            m.insert(k.to_string(), v);
        }
        m
    })
}

pub fn normalize_bongo_keys(token: Option<&Value>) -> Value {
    let mut result = Map::new();
    let Some(map) = token.and_then(Value::as_object) else {
        return Value::Object(result);
    };
    let codes = bongo_key_codes();
    for &mode in LIMIT_BONGO_MODES {
        let Some(list) = map.get(mode).and_then(Value::as_array) else {
            continue;
        };
        let mut keys: Vec<String> = list
            .iter()
            .take(32)
            .map(|k| {
                k.as_str()
                    .filter(|s| codes.contains_key(*s))
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        while keys.last().is_some_and(|s| s.is_empty()) {
            keys.pop();
        }
        if !keys.is_empty() {
            result.insert(mode.to_string(), json!(keys));
        }
    }
    Value::Object(result)
}

pub fn bongo_source_bindings(settings: Option<&Value>) -> Value {
    let norm = normalize_bongo_keys(settings.and_then(|s| s.get("bongoKeys")));
    let codes_map = bongo_key_codes();
    let mut bindings = Map::new();
    if let Some(obj) = norm.as_object() {
        for (mode, val) in obj {
            let Some(arr) = val.as_array() else { continue };
            let names: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            let vks: Vec<String> = names
                .iter()
                .map(|c| codes_map.get(*c).copied().unwrap_or(0).to_string())
                .collect();
            bindings.insert(
                mode.clone(),
                json!({
                    "keys": vks.join(","),
                    "key_codes": names.join(","),
                }),
            );
        }
    }
    Value::Object(bindings)
}

pub fn bongo_settings_changed(previous: &Value, settings: &Value) -> bool {
    [
        "bongoMode",
        "bongoKeys",
        "bongoLive2d",
        "bongoTrack",
        "bongoBreath",
        "bongoBlink",
        "bongoFaces",
        "bongoRelativeMouse",
        "bongoSpeed",
    ]
    .iter()
    .any(|k| previous.get(*k) != settings.get(*k))
}

pub fn input_overlay_layout_changed(previous: &Value, settings: &Value) -> bool {
    [
        "inputOverlayKeyboard",
        "inputOverlayMouse",
        "inputOverlayCustomKeys",
    ]
    .iter()
    .any(|k| previous.get(*k) != settings.get(*k))
}

pub fn is_bongo_input_kind(id: &str) -> bool {
    id == OVERLAY_SCENE_BONGO_SOURCE_KIND || id == OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND
}

pub fn set_bongo_source_json(source: &mut Map<String, Value>, uuid: &str, settings: &Value) {
    overlay_scene::set_source_fields(
        source,
        OVERLAY_SCENE_BONGO_SOURCE_NAME,
        uuid,
        OVERLAY_SCENE_BONGO_SOURCE_KIND,
        OVERLAY_SCENE_BONGO_SOURCE_KIND,
        None,
        true,
    );
    let mut ss = source
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mode_raw = settings.get("bongoMode").and_then(Value::as_str).unwrap_or("");
    let mode = if LIMIT_BONGO_MODES.contains(&mode_raw) {
        mode_raw
    } else {
        DEFAULT_BONGO_MODE
    };
    let speed = settings.get("bongoSpeed").and_then(Value::as_f64).unwrap_or(1.0);
    ss.insert("mode".into(), json!(mode));
    ss.insert("Mode".into(), json!(mode));
    ss.insert("width".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_WIDTH as i32));
    ss.insert("height".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_HEIGHT as i32));
    ss.insert("x".into(), json!(0.0));
    ss.insert("y".into(), json!(0.02));
    ss.insert("scale".into(), json!(1.83));
    ss.insert("delay".into(), json!(speed));
    ss.insert("delaytime".into(), json!(speed));
    ss.insert("random_motion".into(), json!(true));
    ss.insert("breath".into(), json!(settings.get("bongoBreath").and_then(Value::as_bool).unwrap_or(true)));
    ss.insert("eyeblink".into(), json!(settings.get("bongoBlink").and_then(Value::as_bool).unwrap_or(true)));
    ss.insert("track".into(), json!(settings.get("bongoTrack").and_then(Value::as_bool).unwrap_or(true)));
    ss.insert("live2d".into(), json!(settings.get("bongoLive2d").and_then(Value::as_bool).unwrap_or(true)));
    ss.insert("relative_mouse".into(), json!(settings.get("bongoRelativeMouse").and_then(Value::as_bool).unwrap_or(true)));
    ss.insert("mouse_horizontal_flip".into(), json!(true));
    ss.insert("mouse_vertical_flip".into(), json!(true));
    ss.insert("mask".into(), json!(settings.get("bongoFaces").and_then(Value::as_bool).unwrap_or(false)));
    ss.insert("key_bindings".into(), bongo_source_bindings(Some(settings)));
    source.insert("settings".into(), Value::Object(ss));
}

pub fn new_bongo_source_json(uuid: &str, settings: &Value) -> Value {
    let mut source = Map::new();
    set_bongo_source_json(&mut source, uuid, settings);
    Value::Object(source)
}

pub fn cursor_setting(settings: &Value, key: &str) -> bool {
    settings.get(key).and_then(Value::as_bool).unwrap_or(true)
}

pub fn get_game_capture_input_settings(settings: &Value) -> Value {
    json!({
        "capture_audio": false,
        "hook_rate": 2,
        "limit_framerate": true,
        "capture_cursor": cursor_setting(settings, "showCursorGameCapture"),
        "capture_overlays": false,
        "anti_cheat_hook": true,
        "capture_mode": "any_fullscreen",
        "window": "",
    })
}

pub fn get_window_capture_input_settings(settings: &Value) -> Value {
    json!({
        "window": settings.get("screenshareGameWindow").and_then(Value::as_str).unwrap_or(""),
        "method": 2,
        "priority": 0,
        "cursor": cursor_setting(settings, "showCursorWindowCapture"),
        "client_area": true,
        "compatibility": false,
        "force_sdr": false,
        "capture_audio": false,
    })
}

pub fn set_window_capture_source_json(source: &mut Map<String, Value>, uuid: &str, settings: &Value) {
    overlay_scene::set_source_fields(
        source,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
        uuid,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND,
        None,
        true,
    );
    source.insert("settings".into(), get_window_capture_input_settings(settings));
}

pub fn new_window_capture_source_json(uuid: &str, settings: &Value) -> Value {
    let mut source = Map::new();
    set_window_capture_source_json(&mut source, uuid, settings);
    Value::Object(source)
}

pub fn input_overlay_source_settings(image: &str, layout: &str) -> Value {
    json!({
        "io.input_source": "This computer",
        "io.overlay_image": image,
        "io.layout_file": layout,
    })
}

pub fn set_input_overlay_source_json(
    source: &mut Map<String, Value>,
    name: &str,
    uuid: &str,
    image: &str,
    layout: &str,
) -> Result<(), String> {
    if image.trim().is_empty() || layout.trim().is_empty() {
        return Err(locales::message("settings.inputOverlayFilesAreMissing", &[]));
    }
    overlay_scene::set_source_fields(
        source,
        name,
        uuid,
        OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND,
        OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND,
        None,
        true,
    );
    source.insert(
        "settings".into(),
        input_overlay_source_settings(&image.replace('\\', "/"), &layout.replace('\\', "/")),
    );
    Ok(())
}

pub fn set_scene_item_base_json(item: &mut Map<String, Value>, name: &str, visible: bool) {
    item.insert("name".into(), json!(name));
    item.insert("visible".into(), json!(visible));
    item.insert("locked".into(), json!(false));
    item.insert("rot".into(), json!(0.0));
    item.insert("align".into(), json!(5));
    item.insert("bounds_type".into(), json!(0));
    item.insert("bounds_align".into(), json!(0));
    item.insert("bounds_crop".into(), json!(false));
    item.insert("crop_left".into(), json!(0));
    item.insert("crop_top".into(), json!(0));
    item.insert("crop_right".into(), json!(0));
    item.insert("crop_bottom".into(), json!(0));
    item.insert("bounds".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_rel".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("scale_filter".into(), json!("disable"));
    item.insert("blend_method".into(), json!("default"));
    item.insert("blend_type".into(), json!("normal"));
    item.insert("private_settings".into(), json!({}));
}

pub fn set_main_capture_scene_item_json(item: &mut Map<String, Value>, name: &str, preset: &Value) {
    let mut cw = preset
        .get("video")
        .and_then(|v| v.get("baseWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mut ch = preset
        .get("video")
        .and_then(|v| v.get("baseHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if cw <= 0.0 || ch <= 0.0 {
        cw = OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH as f64;
        ch = OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT as f64;
    }
    let visible = item.get("visible").and_then(Value::as_bool).unwrap_or(true);
    let t = main_capture_transform(name, preset);
    set_scene_item_base_json(item, name, visible);
    let src_w = t["sourceWidth"].as_f64().unwrap_or(cw);
    let src_h = t["sourceHeight"].as_f64().unwrap_or(ch);
    let pos_x = t["positionX"].as_f64().unwrap_or(0.0);
    let pos_y = t["positionY"].as_f64().unwrap_or(0.0);
    let scale_x = t["scaleX"].as_f64().unwrap_or(1.0);
    let scale_y = t["scaleY"].as_f64().unwrap_or(1.0);
    item.insert("scale_ref".into(), json!({ "x": src_w, "y": src_h }));
    item.insert("pos".into(), json!({ "x": pos_x, "y": pos_y }));
    item.insert(
        "pos_rel".into(),
        json!({ "x": (pos_x - cw / 2.0) / (ch / 2.0), "y": (pos_y - ch / 2.0) / (ch / 2.0) }),
    );
    item.insert("scale".into(), json!({ "x": scale_x, "y": scale_y }));
    item.insert("scale_rel".into(), json!({ "x": 1.0, "y": 1.0 }));
    item.insert("group_item_backup".into(), json!(false));
    if t.get("boundsType").and_then(Value::as_str) == Some("OBS_BOUNDS_SCALE_INNER") {
        item.insert("bounds_type".into(), json!(2));
        item.insert("bounds".into(), json!({ "x": cw, "y": ch }));
        item.insert("bounds_rel".into(), json!({ "x": 2.0 * cw / ch, "y": 2.0 }));
    }
}

pub fn set_window_capture_scene_item_json(
    item: &mut Map<String, Value>,
    uuid: &str,
    preset: &Value,
    visible: bool,
) {
    set_main_capture_scene_item_json(item, OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME, preset);
    item.insert("source_uuid".into(), json!(uuid));
    item.insert("visible".into(), json!(visible));
}

pub fn set_bongo_scene_item_json(
    item: &mut Map<String, Value>,
    uuid: &str,
    preset: &Value,
    visible: bool,
    settings: Option<&Value>,
) {
    let cw = preset
        .get("video")
        .and_then(|v| v.get("baseWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ch = preset
        .get("video")
        .and_then(|v| v.get("baseHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let t = bongo_transform(preset, settings);
    set_scene_item_base_json(item, OVERLAY_SCENE_BONGO_SOURCE_NAME, visible);
    item.insert("rot".into(), t["rotation"].clone());
    item.insert("source_uuid".into(), json!(uuid));
    item.insert(
        "scale_ref".into(),
        json!({ "x": OVERLAY_SCENE_BONGO_SOURCE_WIDTH, "y": OVERLAY_SCENE_BONGO_SOURCE_HEIGHT }),
    );
    let pos_x = t["positionX"].as_f64().unwrap_or(0.0);
    let pos_y = t["positionY"].as_f64().unwrap_or(0.0);
    let scale_x = t["scaleX"].as_f64().unwrap_or(1.0);
    let scale_y = t["scaleY"].as_f64().unwrap_or(1.0);
    item.insert("pos".into(), json!({ "x": pos_x, "y": pos_y }));
    item.insert(
        "pos_rel".into(),
        json!({ "x": (pos_x - cw / 2.0) / (ch / 2.0), "y": (pos_y - ch / 2.0) / (ch / 2.0) }),
    );
    item.insert("scale".into(), json!({ "x": scale_x, "y": scale_y }));
    item.insert(
        "scale_rel".into(),
        json!({
            "x": scale_x * OVERLAY_SCENE_BONGO_SOURCE_HEIGHT / ch,
            "y": scale_y * OVERLAY_SCENE_BONGO_SOURCE_HEIGHT / ch,
        }),
    );
    item.insert("group_item_backup".into(), json!(false));
}

pub fn set_input_overlay_scene_item_json(
    item: &mut Map<String, Value>,
    name: &str,
    preset: &Value,
    visible: bool,
    source_uuid: &str,
    group_backup: bool,
    settings: Option<&Value>,
) {
    let cw = preset
        .get("video")
        .and_then(|v| v.get("baseWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ch = preset
        .get("video")
        .and_then(|v| v.get("baseHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let t = input_overlay_transform(name, preset, settings);
    let files = input_overlay_member_files(name, settings);
    let src_w = files
        .as_ref()
        .map(|f| f.width)
        .unwrap_or(if name == OVERLAY_SCENE_MOUSE_SOURCE_NAME {
            DEFAULT_MOUSE_WIDTH
        } else {
            DEFAULT_KEYBOARD_WIDTH
        });
    let src_h = files
        .as_ref()
        .map(|f| f.height)
        .unwrap_or(if name == OVERLAY_SCENE_MOUSE_SOURCE_NAME {
            DEFAULT_MOUSE_HEIGHT
        } else {
            DEFAULT_KEYBOARD_HEIGHT
        });
    set_scene_item_base_json(item, name, visible);
    if !source_uuid.trim().is_empty() {
        item.insert("source_uuid".into(), json!(source_uuid));
    }
    item.insert("scale_ref".into(), json!({ "x": src_w, "y": src_h }));
    let pos_x = t["positionX"].as_f64().unwrap_or(0.0);
    let pos_y = t["positionY"].as_f64().unwrap_or(0.0);
    let scale_x = t["scaleX"].as_f64().unwrap_or(1.0);
    let scale_y = t["scaleY"].as_f64().unwrap_or(1.0);
    item.insert("pos".into(), json!({ "x": pos_x, "y": pos_y }));
    item.insert(
        "pos_rel".into(),
        json!({ "x": (pos_x - cw / 2.0) / (ch / 2.0), "y": (pos_y - ch / 2.0) / (ch / 2.0) }),
    );
    item.insert("scale".into(), json!({ "x": scale_x, "y": scale_y }));
    item.insert(
        "scale_rel".into(),
        json!({
            "x": scale_x * OVERLAY_SCENE_INPUT_OVERLAY_GROUP_REF_HEIGHT / ch,
            "y": scale_y * OVERLAY_SCENE_INPUT_OVERLAY_GROUP_REF_HEIGHT / ch,
        }),
    );
    item.insert("group_item_backup".into(), json!(group_backup));
}

pub fn set_input_overlay_group_member_json(
    item: &mut Map<String, Value>,
    name: &str,
    source_uuid: &str,
    id: i64,
    overlay_settings: Option<&Value>,
) {
    const CW: f64 = 2560.0;
    const CH: f64 = 1440.0;
    let fit = input_overlay_member_fit(name, overlay_settings);
    let visible = name != OVERLAY_SCENE_MOUSE_SOURCE_NAME || input_overlay_mouse_shown(overlay_settings);
    set_scene_item_base_json(item, name, visible);
    item.insert("source_uuid".into(), json!(source_uuid));
    item.insert("scale_ref".into(), json!({ "x": CW, "y": CH }));
    item.insert("id".into(), json!(id));
    item.insert("group_item_backup".into(), json!(false));
    item.insert("pos".into(), json!({ "x": fit.x, "y": fit.y }));
    item.insert(
        "pos_rel".into(),
        json!({ "x": (fit.x - CW / 2.0) / (CH / 2.0), "y": (fit.y - CH / 2.0) / (CH / 2.0) }),
    );
    item.insert("scale".into(), json!({ "x": fit.scale, "y": fit.scale }));
    item.insert("scale_rel".into(), json!({ "x": fit.scale, "y": fit.scale }));
    item.insert("show_transition".into(), json!({ "duration": 300 }));
    item.insert("hide_transition".into(), json!({ "duration": 300 }));
}

#[derive(Clone, Debug)]
pub struct InputOverlaySourceRef {
    pub uuid: String,
    pub id: i64,
}

pub fn set_input_overlay_group_source_json(
    group: &mut Map<String, Value>,
    group_uuid: &str,
    input_sources: &HashMap<String, InputOverlaySourceRef>,
    overlay_settings: Option<&Value>,
) {
    group.insert("prev_ver".into(), json!(536936450));
    group.insert("name".into(), json!(OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME));
    group.insert("uuid".into(), json!(group_uuid));
    group.insert("id".into(), json!("group"));
    group.insert("versioned_id".into(), json!("group"));

    let (group_w, group_h) = input_overlay_layouts::group_size(overlay_settings);
    let mut items = Vec::new();
    let mut hotkeys = Map::new();
    for name in [OVERLAY_SCENE_WASD_SOURCE_NAME, OVERLAY_SCENE_MOUSE_SOURCE_NAME] {
        let Some(src) = input_sources.get(name) else {
            continue;
        };
        let mut member = Map::new();
        set_input_overlay_group_member_json(&mut member, name, &src.uuid, src.id, overlay_settings);
        items.push(Value::Object(member));
        hotkeys.insert(format!("libobs.show_scene_item.{}", src.id), json!([]));
        hotkeys.insert(format!("libobs.hide_scene_item.{}", src.id), json!([]));
    }
    group.insert(
        "settings".into(),
        json!({
            "id_counter": 0,
            "custom_size": true,
            "cx": group_w.round_ties_even() as i32,
            "cy": group_h.round_ties_even() as i32,
            "items": Value::Array(items),
        }),
    );
    group.insert("mixers".into(), json!(0));
    group.insert("sync".into(), json!(0));
    group.insert("flags".into(), json!(0));
    group.insert("volume".into(), json!(1.0));
    group.insert("balance".into(), json!(0.5));
    group.insert("enabled".into(), json!(true));
    group.insert("muted".into(), json!(false));
    group.insert("push-to-mute".into(), json!(false));
    group.insert("push-to-mute-delay".into(), json!(0));
    group.insert("push-to-talk".into(), json!(false));
    group.insert("push-to-talk-delay".into(), json!(0));
    group.insert("hotkeys".into(), Value::Object(hotkeys));
    group.insert("deinterlace_mode".into(), json!(0));
    group.insert("deinterlace_field_order".into(), json!(0));
    group.insert("monitoring_type".into(), json!(0));
    group.insert("monitoring_enabled".into(), json!(false));
    group.insert("canvas_uuid".into(), json!("6c69626f-6273-4c00-9d88-c5136d61696e"));
    group.insert("private_settings".into(), json!({}));
}

pub fn set_input_overlay_group_scene_item_json(
    item: &mut Map<String, Value>,
    group_uuid: &str,
    preset: &Value,
    visible: bool,
    settings: Option<&Value>,
) {
    let cw = preset
        .get("video")
        .and_then(|v| v.get("baseWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ch = preset
        .get("video")
        .and_then(|v| v.get("baseHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let t = input_overlay_group_transform(preset, settings);
    let sx = t["scaleX"].as_f64().unwrap_or(1.0);
    let sy = t["scaleY"].as_f64().unwrap_or(1.0);
    let x = t["positionX"].as_f64().unwrap_or(0.0);
    let y = t["positionY"].as_f64().unwrap_or(0.0);
    set_scene_item_base_json(item, OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME, visible);
    item.insert("rot".into(), t["rotation"].clone());
    item.insert("source_uuid".into(), json!(group_uuid));
    item.insert("scale_ref".into(), json!({ "x": cw, "y": ch }));
    item.insert("group_item_backup".into(), json!(false));
    item.insert("pos".into(), json!({ "x": x, "y": y }));
    item.insert(
        "pos_rel".into(),
        json!({ "x": (x - cw / 2.0) / (ch / 2.0), "y": (y - ch / 2.0) / (ch / 2.0) }),
    );
    item.insert("scale".into(), json!({ "x": sx, "y": sy }));
    let scale_rel = overlay_scale_factor(settings);
    item.insert(
        "scale_rel".into(),
        json!({ "x": if overlay_flip_horizontal(settings) { -scale_rel } else { scale_rel }, "y": scale_rel }),
    );
    item.insert("show_transition".into(), json!({ "duration": 0 }));
    item.insert("hide_transition".into(), json!({ "duration": 0 }));
    item.insert("private_settings".into(), json!({ "collapsed": false }));
}

pub fn get_next_json_scene_item_id(items: &[Value]) -> i64 {
    items
        .iter()
        .filter_map(|i| i.get("id").and_then(Value::as_i64))
        .max()
        .unwrap_or(0)
        + 1
}

pub fn move_json_scene_item_after(items: &mut Vec<Value>, target_name: &str, after_name: &str) {
    let Some(pos) = items
        .iter()
        .position(|i| i.get("name").and_then(Value::as_str) == Some(target_name))
    else {
        return;
    };
    let target = items.remove(pos);
    let insert_at = items
        .iter()
        .position(|i| i.get("name").and_then(Value::as_str) == Some(after_name))
        .map(|i| i + 1)
        .unwrap_or(0);
    items.insert(insert_at, target);
}

// motion blur filter helpers
pub fn get_obs_install_root() -> PathBuf {
    if let Some(obs) = constants::resolve_obs_exe()
        && let Some(root) = obs.parent().and_then(|p| p.parent()).and_then(|p| p.parent())
    {
        return root.to_path_buf();
    }
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    PathBuf::from(pf).join("obs-studio")
}

pub fn shaderfilter_motion_blur_path() -> String {
    get_obs_install_root()
        .join("data")
        .join("obs-plugins")
        .join("obs-shaderfilter")
        .join("examples")
        .join("motion_blur.shader")
        .to_string_lossy()
        .replace('\\', "/")
}

pub fn is_motion_blur_shader_file(shader_file: &str) -> bool {
    shader_file
        .replace('\\', "/")
        .to_ascii_lowercase()
        .ends_with("/motion_blur.shader")
}

pub fn motion_blur_strength(settings: &Value) -> f64 {
    let s = settings
        .get("motionBlurStrength")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_MOTION_BLUR_STRENGTH);
    overlay_scene::motion_blur_strength(s)
}

pub fn motion_blur_filter_settings_live(strength: f64) -> Value {
    Value::Object(overlay_scene::motion_blur_filter_settings(
        &shaderfilter_motion_blur_path(),
        strength,
    ))
}

pub fn is_shaderfilter_motion_blur_json(filter: &Map<String, Value>) -> bool {
    if filter.get("id").and_then(Value::as_str) != Some(OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND) {
        return false;
    }
    filter
        .get("settings")
        .and_then(|s| s.get("shader_file_name"))
        .and_then(Value::as_str)
        .is_some_and(is_motion_blur_shader_file)
}

pub fn is_managed_motion_blur_json(filter: &Map<String, Value>, uuid: &str) -> bool {
    let name = filter.get("name").and_then(Value::as_str).unwrap_or("");
    let f_uuid = filter.get("uuid").and_then(Value::as_str).unwrap_or("");
    let f_id = filter.get("id").and_then(Value::as_str).unwrap_or("");
    name == OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME
        || (!uuid.is_empty() && f_uuid == uuid)
        || f_id == OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND
        || is_shaderfilter_motion_blur_json(filter)
}

pub fn set_motion_blur_source_json(source: &mut Map<String, Value>, enabled: bool, strength: f64) {
    let source_name = source
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(uuid) = overlay_scene::motion_blur_filter_uuid(&source_name) else {
        return;
    };
    let mut filters = source
        .get("filters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut updated = false;
    for f in &mut filters {
        if let Some(fobj) = f.as_object_mut()
            && is_managed_motion_blur_json(fobj, uuid)
        {
            overlay_scene::set_source_fields(
                fobj,
                OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME,
                uuid,
                OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
                OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
                Some(motion_blur_filter_settings_live(strength)),
                enabled,
            );
            updated = true;
            break;
        }
    }
    if !updated {
        let mut nf = Map::new();
        overlay_scene::set_source_fields(
            &mut nf,
            OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME,
            uuid,
            OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
            OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
            Some(motion_blur_filter_settings_live(strength)),
            enabled,
        );
        filters.push(Value::Object(nf));
    }
    source.insert("filters".into(), Value::Array(filters));
}

pub fn remove_motion_blur_source_json(source: &mut Map<String, Value>) {
    let source_name = source
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(uuid) = overlay_scene::motion_blur_filter_uuid(&source_name) else {
        return;
    };
    if let Some(filters) = source.get_mut("filters").and_then(Value::as_array_mut) {
        filters.retain(|f| {
            f.as_object()
                .is_none_or(|fobj| !is_managed_motion_blur_json(fobj, uuid))
        });
    }
}

// overlay opacity filter JSON helpers
pub fn overlay_opacity_filter_settings_live(
    opacity_percent: i32,
    legacy_percent: bool,
    settings: Option<&Value>,
) -> Value {
    let mult = overlay_scene::color_value(
        &overlay_hex_color(settings, "overlayColorMultiply", DEFAULT_OVERLAY_COLOR_MULTIPLY),
        DEFAULT_OVERLAY_COLOR_MULTIPLY,
    );
    let add = overlay_scene::color_value(
        &overlay_hex_color(settings, "overlayColorAdd", DEFAULT_OVERLAY_COLOR_ADD),
        DEFAULT_OVERLAY_COLOR_ADD,
    );
    Value::Object(overlay_scene::opacity_filter_settings(
        opacity_percent,
        overlay_hue_shift_value(settings),
        mult,
        add,
        legacy_percent,
    ))
}

pub fn overlay_opacity_filter_uses_legacy_percent(
    kind: &str,
    settings: Option<&Map<String, Value>>,
) -> bool {
    if kind == OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND {
        return false;
    }
    if kind == OVERLAY_SCENE_OPACITY_FILTER_KIND {
        return true;
    }
    if let Some(s) = settings {
        if s.get("versioned_id").and_then(Value::as_str) == Some(OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND) {
            return false;
        }
        if s.get("opacity").and_then(Value::as_f64).is_some_and(|v| v > 1.0) {
            return true;
        }
    }
    false
}

pub fn is_managed_overlay_opacity_json(filter: &Map<String, Value>, uuid: &str) -> bool {
    let name = filter.get("name").and_then(Value::as_str).unwrap_or("");
    let f_uuid = filter.get("uuid").and_then(Value::as_str).unwrap_or("");
    name == OVERLAY_SCENE_OPACITY_FILTER_NAME || (!uuid.is_empty() && f_uuid == uuid)
}

pub fn set_overlay_opacity_source_json(source: &mut Map<String, Value>, settings: &Value) {
    let source_name = source
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(uuid) = overlay_scene::opacity_filter_uuid(&source_name) else {
        return;
    };
    let opacity = overlay_opacity_value(Some(settings));
    let has_color = has_overlay_color_adjustments(Some(settings));

    let raw_filters = source
        .get("filters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut kept: Vec<Value> = Vec::new();
    let mut managed_idx: Option<usize> = None;
    for f in raw_filters {
        let is_managed = f.as_object().is_some_and(|o| is_managed_overlay_opacity_json(o, uuid));
        if !is_managed {
            kept.push(f);
        } else if managed_idx.is_none() {
            managed_idx = Some(kept.len());
            kept.push(f);
        }
    }
    if let Some(idx) = managed_idx {
        if let Some(mf) = kept[idx].as_object_mut() {
            let id = mf.get("id").and_then(Value::as_str).unwrap_or("");
            let vid = mf.get("versioned_id").and_then(Value::as_str).unwrap_or("");
            let legacy = id == OVERLAY_SCENE_OPACITY_FILTER_KIND
                && vid != OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND;
            let op_settings = overlay_opacity_filter_settings_live(opacity, legacy, Some(settings));
            let mut fs_obj = mf
                .get("settings")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(add_map) = op_settings.as_object() {
                for (k, v) in add_map {
                    fs_obj.insert(k.clone(), v.clone());
                }
            }
            mf.insert("settings".into(), Value::Object(fs_obj));
            mf.insert("enabled".into(), Value::Bool(true));
        }
    } else if opacity < LIMIT_OVERLAY_OPACITY_MAX || has_color {
        let mut nf = Map::new();
        overlay_scene::set_source_fields(
            &mut nf,
            OVERLAY_SCENE_OPACITY_FILTER_NAME,
            uuid,
            OVERLAY_SCENE_OPACITY_FILTER_KIND,
            OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND,
            Some(overlay_opacity_filter_settings_live(opacity, false, Some(settings))),
            true,
        );
        kept.push(Value::Object(nf));
    }

    if !kept.is_empty() {
        source.insert("filters".into(), Value::Array(kept));
    } else {
        source.remove("filters");
    }
}
