// replaykit_settings.json schema: defaults, per-field validation/coercion, normalization, read/write,
// icon helpers, auto-game-list window-token codec, and live OBS scene item helpers
use crate::locales;
use crate::log;
use crate::obs_request::{self};
use crate::settings::{
    bridge, displays, http as settings_http, store, themes,
};
use crate::shared::windows_env;
use crate::shared_values::*;
use crate::state::constants;
use crate::win32;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::*;

pub(super) fn invalid_setting(key: &str) -> String {
    locales::message("settings.settingValueNotValid", &[("name", key.to_string())])
}

pub(super) fn setting_out_of_range(key: &str, min: f64, max: f64) -> String {
    let fmt = |v: f64| {
        if v.fract() == 0.0 {
            format!("{}", v as i64)
        } else {
            format!("{v}")
        }
    };
    locales::message(
        "settings.settingMustBeBetween",
        &[
            ("name", key.to_string()),
            ("min", fmt(min)),
            ("max", fmt(max)),
        ],
    )
}

pub(super) fn scalar_to_string(token: &Value) -> String {
    match token {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => token.to_string(),
    }
}

pub fn get_bool_setting(data: &Map<String, Value>, key: &str, default_val: bool) -> Result<bool, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val);
    };
    if let Some(b) = token.as_bool() {
        return Ok(b);
    }
    if let Some(s) = token.as_str() {
        match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => return Ok(true),
            "false" | "0" | "no" | "off" => return Ok(false),
            _ => {}
        }
    }
    Err(invalid_setting(key))
}

pub fn get_int_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: i32,
    min: i32,
    max: i32,
) -> Result<i32, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val);
    };
    let parsed = match token {
        Value::Number(n) => n.as_i64().and_then(|v| i32::try_from(v).ok()),
        Value::String(s) => s.trim().parse::<i32>().ok(),
        _ => None,
    };
    let Some(n) = parsed else {
        return Err(invalid_setting(key));
    };
    if n < min || n > max {
        return Err(setting_out_of_range(key, min as f64, max as f64));
    }
    Ok(n)
}

pub fn get_float_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: f64,
    min: f64,
    max: f64,
) -> Result<f64, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val);
    };
    let parsed = match token {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let Some(n) = parsed else {
        return Err(invalid_setting(key));
    };
    if !n.is_finite() || n < min || n > max {
        return Err(setting_out_of_range(key, min, max));
    }
    Ok(n)
}

pub fn get_hex_color_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    let v = scalar_to_string(token).trim().to_ascii_lowercase();
    if v.len() == 7 && v.starts_with('#') && v[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(v)
    } else {
        Err(invalid_setting(key))
    }
}

pub fn get_enum_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
    allowed: &[&str],
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    let v = scalar_to_string(token).trim().to_string();
    if allowed.iter().any(|&a| a == v) {
        Ok(v)
    } else {
        Err(invalid_setting(key))
    }
}

pub(super) fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20)
}

pub fn get_text_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
    max_len: usize,
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    if token.is_null() {
        return Ok(default_val.to_string());
    }
    let v = scalar_to_string(token).trim().to_string();
    if v.is_empty() {
        return Ok(default_val.to_string());
    }
    if v.chars().count() > max_len || has_control_char(&v) {
        return Err(invalid_setting(key));
    }
    Ok(v)
}

pub(super) fn version_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+(?:\.\d+){0,3}$").unwrap())
}

pub fn get_version_marker_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    if token.is_null() {
        return Ok(default_val.to_string());
    }
    let v = scalar_to_string(token).trim().to_string();
    if v.is_empty() {
        return Ok(String::new());
    }
    if v.len() > 32 || !version_marker_re().is_match(&v) {
        return Err(invalid_setting(key));
    }
    Ok(v)
}

pub fn strip_wrapping_quotes(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        v[1..v.len() - 1].trim().to_string()
    } else {
        v.to_string()
    }
}

pub(super) fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(end_rel) = input[i + 1..].find('%')
            && end_rel > 0
        {
            let var = &input[i + 1..i + 1 + end_rel];
            if let Ok(val) = std::env::var(var) {
                out.push_str(&val);
                i += end_rel + 2;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(super) fn is_windows_rooted(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || path.starts_with("\\\\")
        || path.starts_with("//")
        || path.starts_with('\\')
        || path.starts_with('/')
}

pub(super) fn clean_full_path(path: &str) -> String {
    let replaced = path.replace('/', "\\");
    let p = Path::new(&replaced);
    let mut parts: Vec<String> = Vec::new();
    let mut prefix = String::new();
    for comp in p.components() {
        match comp {
            std::path::Component::Prefix(pr) => {
                prefix = pr.as_os_str().to_string_lossy().to_string();
            }
            std::path::Component::RootDir => {
                prefix.push('\\');
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::Normal(s) => {
                parts.push(s.to_string_lossy().to_string());
            }
        }
    }
    if prefix.is_empty() {
        parts.join("\\")
    } else if parts.is_empty() {
        prefix
    } else {
        format!("{}{}", prefix, parts.join("\\"))
    }
}

pub fn resolve_clip_dir_setting(value: Option<&str>) -> Result<String, String> {
    let cleaned = strip_wrapping_quotes(value.unwrap_or(""));
    if cleaned.is_empty() {
        return Ok(String::new());
    }
    if cleaned.len() > 4096 {
        return Err(locales::message("settings.clipFolderPathIsTooLong", &[]));
    }
    let expanded = expand_env_vars(&cleaned);
    if !is_windows_rooted(&expanded) {
        return Err(locales::message("settings.clipFolderMustBeAnAbsolute", &[]));
    }
    Ok(clean_full_path(&expanded))
}

pub(super) fn obs_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^OBS_KEY_[A-Z0-9_]{1,48}$").unwrap())
}

pub fn normalize_hotkey_combo(
    value: Option<&Value>,
    default_val: Value,
    setting_name: &str,
) -> Result<Value, String> {
    let Some(v) = value else {
        return Ok(default_val);
    };
    if v.is_null() {
        return Ok(default_val);
    }
    let Some(data) = v.as_object() else {
        return Ok(json!({}));
    };
    let key_raw = data.get("key").and_then(Value::as_str).unwrap_or("").trim();
    if key_raw.is_empty() {
        return Ok(json!({}));
    }
    if !obs_key_re().is_match(key_raw) {
        return Err(invalid_setting(setting_name));
    }
    let mut out = Map::new();
    out.insert("key".into(), Value::String(key_raw.to_string()));
    for &modifier in HOTKEY_MODIFIERS_ORDER {
        if data.contains_key(modifier) && get_bool_setting(data, modifier, false)? {
            out.insert(modifier.to_string(), Value::Bool(true));
        }
    }
    Ok(Value::Object(out))
}

pub fn normalize_clip_keybind(value: Option<&Value>) -> Result<Value, String> {
    normalize_hotkey_combo(value, json!({ "key": DEFAULT_CLIP_KEY }), "clipKeybind")
}

pub fn normalize_recording_keybind(value: Option<&Value>) -> Result<Value, String> {
    normalize_hotkey_combo(value, json!({}), "recordingKeybind")
}

pub fn normalize_open_clips_keybind(value: Option<&Value>) -> Result<Value, String> {
    let mut def = Map::new();
    def.insert(DEFAULT_OPEN_CLIPS_MODIFIER.to_string(), Value::Bool(true));
    def.insert("key".to_string(), Value::String(DEFAULT_OPEN_CLIPS_KEY.to_string()));
    normalize_hotkey_combo(value, Value::Object(def), "openClipsKeybind")
}

pub fn normalize_extra_keybind(value: Option<&Value>, setting_name: &str) -> Result<Value, String> {
    normalize_hotkey_combo(value, json!({}), setting_name)
}

pub(super) fn capture_display_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(\\\\\?\\DISPLAY#[A-Za-z0-9&#_{}.\-]+|\\\\\.\\DISPLAY\d{1,2})$").unwrap()
    })
}

pub fn normalize_capture_display(value: Option<&Value>) -> String {
    let v = value.and_then(Value::as_str).unwrap_or("").trim();
    if v.is_empty() || v.len() > 260 || v.eq_ignore_ascii_case("primary") {
        return "primary".into();
    }
    if capture_display_re().is_match(v) {
        v.to_string()
    } else {
        "primary".into()
    }
}

pub fn capture_display_options(current: &str) -> Value {
    let active = displays::active();
    let primary = active.iter().find(|d| d.primary);
    let mut options = vec![json!({
        "value": "primary",
        "label": locales::message("common.primaryDisplay", &[]),
        "blurb": match primary {
            Some(p) => locales::message("settings.displayNowName", &[("name", p.name.clone())]),
            None => locales::message("settings.displayFollowsPrimary", &[]),
        },
    })];
    let mut current_listed = current == "primary";
    for d in &active {
        let label = if d.width > 0 {
            format!("{} ({}x{})", d.name, d.width, d.height)
        } else {
            d.name.clone()
        };
        let blurb = if d.primary {
            locales::message("settings.displayPrimary", &[])
        } else {
            String::new()
        };
        options.push(json!({ "value": d.id, "label": label, "blurb": blurb }));
        if d.id.eq_ignore_ascii_case(current) {
            current_listed = true;
        }
    }
    if !current_listed {
        options.push(json!({
            "value": current,
            "label": locales::message("settings.displayNotConnected", &[]),
            "blurb": locales::message("settings.displayShownAgain", &[]),
        }));
    }
    Value::Array(options)
}

pub fn sync_capture_display_from_obs(mut settings: Value) -> Value {
    let input = obs_request::invoke(
        "GetInputSettings",
        Some(&json!({ "inputName": OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME })),
        3000,
    );
    if !input.ok {
        return settings;
    }
    let wanted = normalize_capture_display(
        input
            .data
            .as_ref()
            .and_then(|d| d.get("inputSettings"))
            .and_then(|s| s.get(WANTED_MONITOR_KEY)),
    );
    if settings.get("captureDisplay").and_then(Value::as_str) == Some(wanted.as_str()) {
        return settings;
    }
    if let Some(obj) = settings.as_object_mut() {
        obj.insert("captureDisplay".into(), Value::String(wanted));
    }
    let _ = write_settings(&settings);
    settings
}

pub fn display_capture_method_settings() -> Value {
    if !windows_env::prefer_wgc() {
        return json!({});
    }
    let input = obs_request::invoke(
        "GetInputSettings",
        Some(&json!({ "inputName": OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME })),
        3000,
    );
    if !input.ok && input.code != 600 {
        return json!({});
    }
    let current = if input.ok {
        input
            .data
            .as_ref()
            .and_then(|d| d.get("inputSettings"))
            .and_then(Value::as_object)
    } else {
        None
    };
    match windows_env::display_capture_default(current) {
        Some(method) => json!({ windows_env::CAPTURE_METHOD_KEY: method }),
        None => json!({}),
    }
}

pub fn apply_capture_display_live(settings: &Value) -> Value {
    let wanted = settings
        .get("captureDisplay")
        .and_then(Value::as_str)
        .unwrap_or("primary");
    let active = displays::active();
    let chosen = if wanted == "primary" {
        active.iter().find(|d| d.primary)
    } else {
        active.iter().find(|d| d.id.eq_ignore_ascii_case(wanted))
    };
    let mut input_settings = Map::new();
    input_settings.insert(WANTED_MONITOR_KEY.into(), Value::String(wanted.to_string()));
    if let Some(c) = chosen {
        input_settings.insert("monitor_id".into(), Value::String(c.id.clone()));
    }
    let set = obs_request::invoke(
        "SetInputSettings",
        Some(&json!({
            "inputName": OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
            "inputSettings": Value::Object(input_settings),
            "overlay": true,
        })),
        3000,
    );
    if set.ok {
        json!({ "applied": ["Display Capture display"], "warnings": [] })
    } else if set.code == 600 {
        json!({ "applied": [], "warnings": [] })
    } else {
        json!({
            "applied": [],
            "warnings": [locales::message("settings.displayCaptureNotUpdatedError", &[("error", set.message)])],
        })
    }
}

pub fn normalize_mic_device_id(value: Option<&str>) -> String {
    let v = value.unwrap_or("").trim();
    if v.is_empty() || v.eq_ignore_ascii_case(bridge::MIC_DEFAULT_ID) {
        return bridge::MIC_DEFAULT_ID.into();
    }
    if bridge::is_valid_mic_id(v) {
        v.to_string()
    } else {
        bridge::MIC_DEFAULT_ID.into()
    }
}

pub fn normalize_overlay_position(value: Option<&Value>) -> Value {
    let mut result = Map::new();
    let Some(map) = value.and_then(Value::as_object) else {
        return Value::Object(result);
    };
    for style in ["input_overlay", "bongo_cat"] {
        let Some(at) = map.get(style).and_then(Value::as_object) else {
            continue;
        };
        let (Some(x), Some(y)) = (
            at.get("x").and_then(Value::as_f64),
            at.get("y").and_then(Value::as_f64),
        ) else {
            continue;
        };
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        if !(-1.0..=2.0).contains(&x) || !(-1.0..=2.0).contains(&y) {
            continue;
        }
        result.insert(style.into(), json!({ "x": x, "y": y }));
    }
    Value::Object(result)
}

pub fn normalize_screenshare_game_overrides(value: Option<&Value>) -> Result<Value, String> {
    let Some(val) = value else {
        return Ok(json!([]));
    };
    if val.is_null() {
        return Ok(json!([]));
    }
    if let Some(s) = val.as_str()
        && s.trim().is_empty()
    {
        return Ok(json!([]));
    }
    let items: Vec<&Value> = if val.is_string() {
        vec![val]
    } else if let Some(arr) = val.as_array() {
        arr.iter().collect()
    } else {
        return Err(invalid_setting("screenshareGameOverrides"));
    };
    if items.len() > SCREENSHARE_GAME_OVERRIDES_MAX {
        return Err(locales::message("settings.autoGameListIsFull", &[]));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if item.is_null() {
            continue;
        }
        let token = if let Some(s) = item.as_str() {
            s.to_string()
        } else if let Some(obj) = item.as_object() {
            obj.get("token")
                .or_else(|| obj.get("value"))
                .map(scalar_to_string)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let Some(entry) = convert_from_obs_window_token(&token)? else {
            return Err(locales::message("settings.invalidAutoGameListEntry", &[]));
        };
        let entry_token = entry
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !seen.insert(entry_token) {
            continue;
        }
        out.push(entry);
    }
    Ok(Value::Array(out))
}

pub fn normalize_share_cover_text(raw: Option<&Map<String, Value>>) -> Result<Value, String> {
    let mut text: Option<String> = raw
        .and_then(|m| m.get("share_cover_text"))
        .filter(|v| !v.is_null())
        .map(|v| scalar_to_string(v).trim().to_string());
    if let Some(ref t) = text
        && (t.chars().count() > LIMIT_SHARE_COVER_TEXT_MAX_LENGTH as usize || has_control_char(t))
    {
        return Err(invalid_setting("share_cover_text"));
    }
    if let Some(m) = raw
        && m.contains_key("share_cover_show_text")
        && !m["share_cover_show_text"].is_null()
    {
        if !get_bool_setting(m, "share_cover_show_text", true)? {
            return Ok(Value::String(String::new()));
        }
        if text.as_deref() == Some("") {
            text = None;
        }
    }
    Ok(match text {
        None => Value::Null,
        Some(s) => Value::String(s),
    })
}

pub fn get_alpha_color_setting(
    data: &Map<String, Value>,
    key: &str,
    default_val: &str,
) -> Result<String, String> {
    let Some(token) = data.get(key) else {
        return Ok(default_val.to_string());
    };
    if token.is_null() {
        return Ok(default_val.to_string());
    }
    let v = scalar_to_string(token).trim().to_ascii_lowercase();
    if v.is_empty() {
        return Ok(default_val.to_string());
    }
    if v.starts_with('#') && v[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        if v.len() == 7 {
            return Ok(v);
        }
        if v.len() == 9 {
            return Ok(if v.ends_with("ff") { v[..7].to_string() } else { v });
        }
    }
    Err(invalid_setting(key))
}

pub(super) fn try_layout_number(token: Option<&Value>, min: f64, max: f64) -> Option<f64> {
    let v = token?.as_f64()?;
    if v.is_finite() && v >= min && v <= max {
        Some(v)
    } else {
        None
    }
}

pub fn normalize_share_cover_layout(value: Option<&Value>) -> Value {
    let mut result = default_share_cover_layout();
    let Some(map) = value.and_then(Value::as_object) else {
        return result;
    };
    for item in ["icon", "text"] {
        let Some(given) = map.get(item).and_then(Value::as_object) else {
            continue;
        };
        let Some(target) = result.get_mut(item).and_then(Value::as_object_mut) else {
            continue;
        };
        if let Some(x) = try_layout_number(
            given.get("x"),
            SHARE_COVER_LAYOUT_POSITION_MIN,
            SHARE_COVER_LAYOUT_POSITION_MAX,
        ) {
            target.insert("x".into(), json!((x * 100.0).round() / 100.0));
        }
        if let Some(y) = try_layout_number(
            given.get("y"),
            SHARE_COVER_LAYOUT_POSITION_MIN,
            SHARE_COVER_LAYOUT_POSITION_MAX,
        ) {
            target.insert("y".into(), json!((y * 100.0).round() / 100.0));
        }
        if let Some(sc) = try_layout_number(
            given.get("scale"),
            SHARE_COVER_LAYOUT_SCALE_MIN as f64,
            SHARE_COVER_LAYOUT_SCALE_MAX as f64,
        ) {
            target.insert("scale".into(), json!(sc.round() as i32));
        }
        if let Some(rot) = try_layout_number(
            given.get("rotation"),
            SHARE_COVER_LAYOUT_ROTATION_MIN as f64,
            SHARE_COVER_LAYOUT_ROTATION_MAX as f64,
        ) {
            target.insert("rotation".into(), json!(rot.round() as i32));
        }
    }
    result
}

pub fn normalize_theme(value: Option<&str>) -> String {
    let v = value.unwrap_or("").trim();
    if v.is_empty() || v == "default" {
        return "default".into();
    }
    if v == "custom" {
        return "custom".into();
    }
    if themes::is_preset(v) {
        return v.to_string();
    }
    if let Some(rest) = v.strip_prefix("user/")
        && let Some(name) = Path::new(rest).file_stem().and_then(|s| s.to_str())
        && !name.is_empty()
        && constants::user_themes_dir().join(format!("{name}.json")).is_file()
    {
        return format!("user/{name}");
    }
    "default".into()
}

pub fn normalize_theme_custom(raw: Option<&Value>, defaults: &Value) -> Value {
    let src = raw.and_then(Value::as_object);
    let mut out = Map::new();
    for k in ["bg", "panel", "field", "text", "accent", "border", "danger"] {
        let fb = defaults.get(k).and_then(Value::as_str).unwrap_or("#000000");
        let val = src.and_then(|m| m.get(k)).and_then(Value::as_str);
        out.insert(k.into(), Value::String(themes::clean_hex(val, fb)));
    }
    out.insert(
        "bar".into(),
        Value::String(themes::clean_optional_hex(
            src.and_then(|m| m.get("bar")).and_then(Value::as_str),
        )),
    );
    out.insert(
        "gradient".into(),
        Value::String(themes::clean_optional_hex(
            src.and_then(|m| m.get("gradient")).and_then(Value::as_str),
        )),
    );
    out.insert(
        "gradients".into(),
        src.and_then(|m| m.get("gradients"))
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    for legacy in [
        "gradientType",
        "gradientAngle",
        "gradientCenterX",
        "gradientCenterY",
        "gradientStops",
    ] {
        if let Some(v) = src.and_then(|m| m.get(legacy)) {
            out.insert(legacy.into(), v.clone());
        }
    }
    let dark = src
        .and_then(|m| m.get("dark"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| defaults.get("dark").and_then(Value::as_bool).unwrap_or(true));
    out.insert("dark".into(), Value::Bool(dark));
    if let Some(off) = src.and_then(|m| m.get("offsets")) {
        out.insert("offsets".into(), off.clone());
    }
    themes::from_custom(&Value::Object(out))
        .map(|t| t.to_seed_json())
        .unwrap_or_else(|| defaults.clone())
}

pub fn user_icon_id_to_path(id: &str) -> Option<PathBuf> {
    let rest = id.strip_prefix("user/")?;
    let name = Path::new(rest).file_name()?.to_str()?;
    if name.is_empty() || !name.to_ascii_lowercase().ends_with(".ico") {
        return None;
    }
    Some(constants::user_icons_dir().join(name))
}

pub fn test_usable_icon_file(path: &str) -> bool {
    if path.trim().is_empty() {
        return false;
    }
    let p = Path::new(path);
    if !p.is_file() {
        return false;
    }
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    APP_ICON_EXTS.contains(&ext.as_str())
}

pub fn normalize_app_icon(value: Option<&str>, custom_path: &str) -> String {
    let v = value.unwrap_or("").trim();
    if v.is_empty() || v == "default" {
        return "default".into();
    }
    if v == "custom" {
        return if test_usable_icon_file(custom_path) {
            "custom".into()
        } else {
            "default".into()
        };
    }
    if v.starts_with("user/") {
        if let Some(up) = user_icon_id_to_path(v)
            && up.is_file()
            && let Some(fname) = up.file_name().and_then(|s| s.to_str())
        {
            return format!("user/{fname}");
        }
        return "default".into();
    }
    let safe = Path::new(v).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if safe.eq_ignore_ascii_case("replaykit.ico") || safe != v {
        return "default".into();
    }
    let ext = Path::new(safe)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    if !APP_ICON_EXTS.contains(&ext.as_str()) {
        return "default".into();
    }
    if constants::app_icons_dir().join(safe).is_file() {
        safe.to_string()
    } else {
        "default".into()
    }
}

pub fn resolve_app_icon_path(norm: &Value) -> String {
    let id = norm.get("appIcon").and_then(Value::as_str).unwrap_or("default");
    if id == "default" {
        return String::new();
    }
    if id == "custom" {
        let custom = norm.get("appIconCustomPath").and_then(Value::as_str).unwrap_or("");
        return if test_usable_icon_file(custom) {
            custom.to_string()
        } else {
            String::new()
        };
    }
    if id.starts_with("user/") {
        return user_icon_id_to_path(id)
            .filter(|p| p.is_file())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
    }
    let safe = Path::new(id).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if safe.is_empty() {
        return String::new();
    }
    let p = constants::app_icons_dir().join(safe);
    if p.is_file() {
        p.to_string_lossy().to_string()
    } else {
        String::new()
    }
}

pub fn sanitize_icon_base_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().chars() {
        if c.is_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    let truncated: String = trimmed.chars().take(40).collect();
    if truncated.is_empty() { "icon".into() } else { truncated }
}

pub fn import_custom_icon(src_path: &str) -> Option<String> {
    if !test_usable_icon_file(src_path) {
        return None;
    }
    let dir = constants::user_icons_dir();
    if let Err(e) = fs::create_dir_all(&dir) {
        log::write(&format!("ImportCustomIcon: {e}"));
        return None;
    }
    let hash = match bridge::sha1_file_prefix8(Path::new(src_path)) {
        Ok(h) => h,
        Err(e) => {
            log::write(&format!("ImportCustomIcon: {e}"));
            return None;
        }
    };
    let stem = Path::new(src_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("icon");
    let name = format!("{}-{hash}.ico", sanitize_icon_base_name(stem));
    let dest = dir.join(&name);
    if !dest.is_file()
        && let Err(e) = win32::convert_image_to_ico(Path::new(src_path), &dest)
    {
        log::write(&format!("ImportCustomIcon: {e}"));
        return None;
    }
    Some(format!("user/{name}"))
}

pub fn set_app_icon_and_apply(id: &str) -> Value {
    store::with_save_apply_lock(|| {
        let settings = store::with_gate(|| {
            let mut settings = normalize(&read_settings());
            if let Some(obj) = settings.as_object_mut() {
                obj.insert("appIcon".into(), Value::String(id.to_string()));
            }
            settings = normalize(&settings);
            let _ = write_settings(&settings);
            settings
        });
        settings_http::apply_app_icon_live(&settings)
    })
}

pub fn set_theme_and_apply(id: &str) -> bool {
    store::with_save_apply_lock(|| {
        let settings = store::with_gate(|| {
            let mut settings = normalize(&read_settings());
            if let Some(obj) = settings.as_object_mut() {
                obj.insert("theme".into(), Value::String(id.to_string()));
            }
            settings = normalize(&settings);
            if write_settings(&settings).is_err() {
                return None;
            }
            Some(settings)
        });
        let Some(settings) = settings else {
            return false;
        };
        let _ = themes::apply_to_obs(&settings);
        true
    })
}

pub fn effective_replaykit_icon_path() -> Option<String> {
    let p = resolve_app_icon_path(&normalize(&read_settings()));
    if !p.is_empty() && Path::new(&p).is_file() {
        return Some(p);
    }
    let fallback = constants::obs_icon_path();
    if fallback.is_file() {
        Some(fallback.to_string_lossy().to_string())
    } else {
        None
    }
}

pub fn test_discord_screenshare_enabled(settings: &Value) -> bool {
    settings
        .get("discord_screenshare_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn is_share_audio_driver_installed() -> bool {
    windows_env::vb_cable_installed()
}

