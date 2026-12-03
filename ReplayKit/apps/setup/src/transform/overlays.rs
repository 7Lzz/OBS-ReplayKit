// splice user prefs into bundled obs config files (basic.ini, recordencoder.json, scenes json, user.ini, global.ini)
use crate::config;
use crate::error::SetupError;
use crate::prefs::{self, Preferences};
use crate::shader_filter;
use crate::setup_locale;
use replaykit_shared::overlay_scene::{self, ContentRect, Fit, LayoutDef, PickedLayout};
use replaykit_shared::values::*;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use zip::ZipArchive;

use super::ini::*;
use super::scenes::*;

pub(super) fn rewrite_overlay_path(value: &str) -> String {
    if value.is_empty() {
        return value.to_string();
    }
    let norm = value.replace('\\', "/");
    let Some(caps) = input_overlay_path_re().captures(&norm) else {
        return value.to_string();
    };
    let mut tail = caps["tail"].trim_start_matches(['/', '\\']).to_string();
    let norm_tail = tail.replace('\\', "/");
    let parts: Vec<&str> = norm_tail.split('/').filter(|p| !p.is_empty()).collect();
    if let Some(&first) = parts.first() {
        let lower = first.to_ascii_lowercase();
        if lower.starts_with("input-overlay") && lower.ends_with("-presets") {
            tail = parts[1..].join("/");
        }
    }
    let mut out = config::input_overlay_target().to_path_buf();
    for seg in tail.split('/') {
        if !seg.is_empty() {
            out.push(seg);
        }
    }
    out.to_string_lossy().replace('\\', "/")
}

// re-root the input-overlay sources image/layout settings in place.
pub(super) fn resolve_overlay_paths(src: &mut Map<String, Value>) {
    let settings = src
        .entry("settings".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !settings.is_object() {
        *settings = Value::Object(Map::new());
    }
    if let Some(map) = settings.as_object_mut() {
        for key in ["io.overlay_image", "io.layout_file"] {
            if let Some(val) = map.get(key).and_then(Value::as_str).map(str::to_string) {
                map.insert(key.into(), Value::String(rewrite_overlay_path(&val)));
            }
        }
    }
}

// uuids of every input-overlay source in the scene file.
pub(super) fn collect_overlay_uuids(sources: &[Value]) -> HashSet<String> {
    let mut result = HashSet::new();
    for s in sources.iter().filter_map(Value::as_object) {
        if s.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND)
            && let Some(uuid) = s.get("uuid").and_then(Value::as_str)
            && !uuid.is_empty()
        {
            result.insert(uuid.to_string());
        }
    }
    result
}

// names of groups containing input-overlay sources -- the new scene structure wraps the overlay sources in a group and toggles visibility on the group.
pub(super) fn collect_overlay_group_names(sources: &[Value], groups: &[Value]) -> HashSet<String> {
    let overlay_uuids = collect_overlay_uuids(sources);
    let mut overlay_groups = HashSet::new();
    if overlay_uuids.is_empty() {
        return overlay_groups;
    }
    for grp in groups.iter().filter_map(Value::as_object) {
        if let Some(items) = grp
            .get("settings")
            .and_then(Value::as_object)
            .and_then(|s| s.get("items"))
            .and_then(Value::as_array)
        {
            for item in items.iter().filter_map(Value::as_object) {
                if let Some(su) = item.get("source_uuid").and_then(Value::as_str)
                    && overlay_uuids.contains(su)
                {
                    if let Some(name) = grp.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                    {
                        overlay_groups.insert(name.to_string());
                    }
                    break;
                }
            }
        }
    }
    overlay_groups
}

pub(super) fn selected_overlay_style(prefs: &Preferences) -> &str {
    match prefs.overlay_style.as_str() {
        "input_overlay" | "bongo_cat" | "off" => &prefs.overlay_style,
        _ => "input_overlay",
    }
}

pub(super) fn is_input_overlay_group(group: &Map<String, Value>, overlay_uuids: &HashSet<String>) -> bool {
    group
        .get("settings")
        .and_then(Value::as_object)
        .and_then(|s| s.get("items"))
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().filter_map(Value::as_object).any(|item| {
                item.get("source_uuid")
                    .and_then(Value::as_str)
                    .is_some_and(|u| overlay_uuids.contains(u))
            })
        })
}

pub(super) fn remove_sources_by_uuid_or_id(sources: &mut Vec<Value>, uuids: &HashSet<String>, source_id: &str) {
    sources.retain(|s| {
        let Some(obj) = s.as_object() else {
            return true;
        };
        let id_match = obj.get("id").and_then(Value::as_str) == Some(source_id);
        let uuid_match = obj
            .get("uuid")
            .and_then(Value::as_str)
            .is_some_and(|u| uuids.contains(u));
        !id_match && !uuid_match
    });
}

pub(super) fn remove_bongo_sources(sources: &mut Vec<Value>) {
    let mut set = HashSet::new();
    set.insert(OVERLAY_SCENE_BONGO_SOURCE_UUID.to_string());
    remove_sources_by_uuid_or_id(sources, &set, OVERLAY_SCENE_BONGO_SOURCE_KIND);
    remove_sources_by_uuid_or_id(sources, &set, OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND);
}

pub(super) fn motion_blur_shader_path() -> String {
    shader_filter::motion_blur_shader()
        .to_string_lossy()
        .replace('\\', "/")
}

pub(super) fn new_motion_blur_filter(source_name: &str, enabled: bool, strength: f64) -> Map<String, Value> {
    let mut filter = Map::new();
    let uuid = overlay_scene::motion_blur_filter_uuid(source_name).unwrap_or("");
    let settings = overlay_scene::motion_blur_filter_settings(&motion_blur_shader_path(), strength);
    overlay_scene::set_source_fields(
        &mut filter,
        OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME,
        uuid,
        OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
        OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND,
        Some(Value::Object(settings)),
        enabled,
    );
    filter
}

pub(super) fn is_shaderfilter_motion_blur(filter_obj: &Map<String, Value>) -> bool {
    let shader_file = filter_obj
        .get("settings")
        .and_then(Value::as_object)
        .and_then(|s| s.get("shader_file_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace('\\', "/")
        .to_ascii_lowercase();
    filter_obj.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND)
        && shader_file.ends_with("/motion_blur.shader")
}

pub(super) fn apply_motion_blur_filter(src: &mut Map<String, Value>, enabled: bool, strength: f64) {
    let source_name = src
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(managed_uuid) = overlay_scene::motion_blur_filter_uuid(&source_name) else {
        return;
    };
    let filters_val = src
        .entry("filters".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !filters_val.is_array() {
        *filters_val = Value::Array(Vec::new());
    }
    let filters = filters_val.as_array_mut().unwrap();

    let mut found = false;
    for filter_token in filters.iter_mut() {
        let Some(filter_obj) = filter_token.as_object_mut() else {
            continue;
        };
        if filter_obj.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME)
            || filter_obj.get("uuid").and_then(Value::as_str) == Some(managed_uuid)
            || filter_obj.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND)
            || is_shaderfilter_motion_blur(filter_obj)
        {
            for (k, v) in new_motion_blur_filter(&source_name, enabled, strength) {
                filter_obj.insert(k, v);
            }
            found = true;
            break;
        }
    }
    if !found {
        filters.push(Value::Object(new_motion_blur_filter(
            &source_name,
            enabled,
            strength,
        )));
    }
}

pub(super) fn remove_motion_blur_filter(src: &mut Map<String, Value>) {
    let source_name = src.get("name").and_then(Value::as_str).unwrap_or("");
    let managed_uuid = overlay_scene::motion_blur_filter_uuid(source_name);
    let is_empty = {
        let Some(filters) = src.get_mut("filters").and_then(Value::as_array_mut) else {
            return;
        };
        filters.retain(|item| {
            let Some(obj) = item.as_object() else {
                return true;
            };
            obj.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME)
                && managed_uuid.is_none_or(|u| obj.get("uuid").and_then(Value::as_str) != Some(u))
                && obj.get("id").and_then(Value::as_str) != Some(OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND)
                && !is_shaderfilter_motion_blur(obj)
        });
        filters.is_empty()
    };
    if is_empty {
        src.remove("filters");
    }
}

pub(super) fn new_bongo_source(prefs: &Preferences) -> Map<String, Value> {
    let mut source = Map::new();
    let settings = json!({
        "Mode": prefs.bongo_mode,
        "mode": prefs.bongo_mode,
        "width": OVERLAY_SCENE_BONGO_SOURCE_WIDTH as i64,
        "height": OVERLAY_SCENE_BONGO_SOURCE_HEIGHT as i64,
        "x": 0.0,
        "y": 0.02,
        "scale": 1.83,
        "delay": 1.0,
        "delaytime": 1.0,
        "random_motion": true,
        "breath": true,
        "eyeblink": true,
        "track": true,
        "live2d": true,
        "relative_mouse": true,
        "mouse_horizontal_flip": true,
        "mouse_vertical_flip": true,
        "mask": false,
    });
    overlay_scene::set_source_fields(
        &mut source,
        OVERLAY_SCENE_BONGO_SOURCE_NAME,
        OVERLAY_SCENE_BONGO_SOURCE_UUID,
        OVERLAY_SCENE_BONGO_SOURCE_KIND,
        OVERLAY_SCENE_BONGO_SOURCE_KIND,
        Some(settings),
        true,
    );
    source
}

pub(super) fn ensure_bongo_source(sources: &mut Vec<Value>, prefs: &Preferences) -> String {
    for src_token in sources.iter_mut() {
        let Some(src) = src_token.as_object_mut() else {
            continue;
        };
        let is_match = src.get("uuid").and_then(Value::as_str) == Some(OVERLAY_SCENE_BONGO_SOURCE_UUID)
            || src.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_BONGO_SOURCE_KIND)
            || src.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND);
        if is_match {
            src.insert("name".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_NAME));
            src.insert("id".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_KIND));
            src.insert("versioned_id".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_KIND));
            src.insert("enabled".into(), json!(true));
            let new_settings = new_bongo_source(prefs)
                .remove("settings")
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(settings) = settings_val.as_object_mut() {
                for (k, v) in new_settings {
                    settings.insert(k, v);
                }
            }
            let uuid = src
                .get("uuid")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let u = uuid::Uuid::new_v4().to_string();
                    src.insert("uuid".into(), Value::String(u.clone()));
                    u
                });
            return uuid;
        }
    }
    sources.push(Value::Object(new_bongo_source(prefs)));
    OVERLAY_SCENE_BONGO_SOURCE_UUID.to_string()
}

// the mouse cursor choice for one kind of capture as the settings file of the helper holds it; on when the file or the key is not there, like the default of the helper
pub(super) fn cursor_setting(key: &str) -> bool {
    runtime_flag(key, true)
}

pub(super) fn runtime_string(key: &str, fallback: &str) -> String {
    let path = prefs::runtime_settings_file();
    let Ok(raw) = fs::read_to_string(&path) else {
        return fallback.to_string();
    };
    let Ok(val) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return fallback.to_string();
    };
    match val.get(key).and_then(Value::as_str).map(str::trim) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => fallback.to_string(),
    }
}

// one hotkey of the settings file of the helper, or None when it is not there, not a combo or has no key
pub(super) fn runtime_keybind(key: &str) -> Option<Map<String, Value>> {
    let path = prefs::runtime_settings_file();
    let raw = fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let combo = val.get(key)?.as_object()?;
    let key_str = combo.get("key")?.as_str()?;
    if key_str.trim().is_empty() {
        return None;
    }
    let mut dict = Map::new();
    dict.insert("key".into(), Value::String(key_str.to_string()));
    for &mod_name in HOTKEY_MODIFIERS_ORDER {
        if combo.get(mod_name).and_then(Value::as_bool) == Some(true) {
            dict.insert(mod_name.into(), Value::Bool(true));
        }
    }
    Some(dict)
}

// one on or off setting of the settings file of the helper; the given value stands in when the file or the key is not there
pub(super) fn runtime_flag(key: &str, fallback: bool) -> bool {
    let path = prefs::runtime_settings_file();
    let Ok(raw) = fs::read_to_string(&path) else {
        return fallback;
    };
    let Ok(val) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return fallback;
    };
    val.get(key).and_then(Value::as_bool).unwrap_or(fallback)
}

// track 1 of a recording is the mix players use; with separate audio tracks on, the pc audio, discord and the microphone also get track 2, 3 and 4 of their own

pub(super) fn scene_rel_pos(x: f64, y: f64, canvas_w: f64, canvas_h: f64) -> Value {
    json!({
        "x": (x - canvas_w / 2.0) / (canvas_h / 2.0),
        "y": (y - canvas_h / 2.0) / (canvas_h / 2.0),
    })
}

pub(super) fn overlay_scale_factor(prefs: &Preferences) -> f64 {
    overlay_scene::scale_factor(prefs.overlay_scale)
}

pub(super) fn overlay_opacity_value(prefs: &Preferences) -> i32 {
    overlay_scene::opacity(prefs.overlay_opacity)
}

pub(super) fn overlay_hue_shift_value(prefs: &Preferences) -> f64 {
    overlay_scene::hue_shift(prefs.overlay_hue_shift)
}

pub(super) fn overlay_hex_color(prefs: &Preferences, attr: &str, default: &str) -> String {
    let raw = if attr == "overlay_color_multiply" {
        &prefs.overlay_color_multiply
    } else {
        &prefs.overlay_color_add
    };
    overlay_scene::hex_color(raw, default)
}

pub(super) fn has_overlay_color_adjustments(prefs: &Preferences) -> bool {
    overlay_scene::has_color_adjustments(
        overlay_hue_shift_value(prefs),
        &overlay_hex_color(prefs, "overlay_color_multiply", "#ffffff"),
        &overlay_hex_color(prefs, "overlay_color_add", "#000000"),
    )
}

pub(super) fn overlay_opacity_filter_settings(prefs: &Preferences, legacy_percent: bool) -> Map<String, Value> {
    overlay_scene::opacity_filter_settings(
        overlay_opacity_value(prefs),
        overlay_hue_shift_value(prefs),
        overlay_scene::color_value(
            &overlay_hex_color(prefs, "overlay_color_multiply", "#ffffff"),
            "#ffffff",
        ),
        overlay_scene::color_value(
            &overlay_hex_color(prefs, "overlay_color_add", "#000000"),
            "#000000",
        ),
        legacy_percent,
    )
}

pub(super) fn new_overlay_opacity_filter(source_name: &str, prefs: &Preferences) -> Value {
    let mut filter = Map::new();
    let uuid = overlay_scene::opacity_filter_uuid(source_name).unwrap_or("");
    overlay_scene::set_source_fields(
        &mut filter,
        OVERLAY_SCENE_OPACITY_FILTER_NAME,
        uuid,
        OVERLAY_SCENE_OPACITY_FILTER_KIND,
        OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND,
        Some(Value::Object(overlay_opacity_filter_settings(prefs, false))),
        true,
    );
    Value::Object(filter)
}

pub(super) fn apply_overlay_opacity_filter(src: &mut Map<String, Value>, prefs: &Preferences) {
    let source_name = src.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let Some(managed_uuid) = overlay_scene::opacity_filter_uuid(&source_name) else {
        return;
    };
    let opacity = overlay_opacity_value(prefs);
    let has_color = has_overlay_color_adjustments(prefs);
    let existing = src
        .remove("filters")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    let mut managed_filter: Option<Map<String, Value>> = None;
    let mut kept_filters: Vec<Value> = Vec::new();
    for item_token in existing {
        if let Some(obj) = item_token.as_object()
            && (obj.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_OPACITY_FILTER_NAME)
                || obj.get("uuid").and_then(Value::as_str) == Some(managed_uuid))
        {
            if managed_filter.is_none() {
                managed_filter = Some(obj.clone());
            }
            continue;
        }
        kept_filters.push(item_token);
    }

    if let Some(mut mf) = managed_filter {
        let versioned_id = mf
            .get("versioned_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let legacy = mf.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_OPACITY_FILTER_KIND)
            && versioned_id != OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND;
        let new_settings = overlay_opacity_filter_settings(prefs, legacy);
        let fs_val = mf
            .entry("settings".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !fs_val.is_object() {
            *fs_val = Value::Object(Map::new());
        }
        if let Some(fs_map) = fs_val.as_object_mut() {
            for (k, v) in new_settings {
                fs_map.insert(k, v);
            }
        }
        mf.insert("enabled".into(), json!(true));
        kept_filters.push(Value::Object(mf));
    } else if opacity < 100 || has_color {
        kept_filters.push(new_overlay_opacity_filter(&source_name, prefs));
    }

    if !kept_filters.is_empty() {
        src.insert("filters".into(), Value::Array(kept_filters));
    }
}

pub(super) fn remove_overlay_opacity_filter(src: &mut Map<String, Value>) {
    let source_name = src.get("name").and_then(Value::as_str).unwrap_or("");
    let managed_uuid = overlay_scene::opacity_filter_uuid(source_name);
    let is_empty = {
        let Some(filters) = src.get_mut("filters").and_then(Value::as_array_mut) else {
            return;
        };
        filters.retain(|item| {
            let Some(obj) = item.as_object() else {
                return true;
            };
            obj.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_OPACITY_FILTER_NAME)
                && managed_uuid.is_none_or(|u| obj.get("uuid").and_then(Value::as_str) != Some(u))
        });
        filters.is_empty()
    };
    if is_empty {
        src.remove("filters");
    }
}

// the keyboard and mouse picked in the settings of the helper, placed in their group by the rule the helper uses (shared/src/overlay_scene.rs)
pub(super) struct InputOverlayState {
    group_w: f64,
    group_h: f64,
    keys_fit: Fit,
    mouse_fit: Fit,
    keyboard_files: Option<PickedLayout>,
    mouse_files: Option<PickedLayout>,
}

pub(super) fn read_input_overlay_layout() -> Result<InputOverlayState, SetupError> {
    let keyboard =
        overlay_scene::find_keyboard(&runtime_string("inputOverlayKeyboard", overlay_scene::DEFAULT_KEYBOARD));
    let mouse =
        overlay_scene::find_mouse(&runtime_string("inputOverlayMouse", overlay_scene::DEFAULT_MOUSE));
    // a custom keyboard is the file the helper wrote for its keys
    let keyboard_files = if keyboard.id == overlay_scene::CUSTOM_LAYOUT {
        let json_path = config::replaykit_config().join(overlay_scene::CUSTOM_FILE);
        let sheet_path = config::replaykit_config().join(overlay_scene::CUSTOM_SHEET_FILE);
        overlay_scene::pick_layout(
            Some(&json_path.to_string_lossy()),
            Some(&sheet_path.to_string_lossy()),
            |p| fs::read_to_string(p).ok(),
            |p| std::path::Path::new(p).is_file(),
        )
    } else {
        pick_bundled_preset(keyboard)?
    };
    let pointer = pick_bundled_preset(mouse)?;
    let (keys_fit, mouse_fit_opt, group_w, group_h) =
        overlay_scene::place_input_overlay(keyboard_files.as_ref(), pointer.as_ref());
    // a mouse that is off stays in the group hidden as the default mouse, shrunk to a point in its corner, the way the helper keeps it
    let mouse_files = match pointer {
        Some(p) => Some(p),
        None => pick_bundled_preset(overlay_scene::find_mouse(overlay_scene::DEFAULT_MOUSE))?,
    };
    let mouse_fit = mouse_fit_opt.unwrap_or(Fit {
        x: 0.0,
        y: 0.0,
        scale: 0.001,
    });
    Ok(InputOverlayState {
        group_w,
        group_h,
        keys_fit,
        mouse_fit,
        keyboard_files,
        mouse_files,
    })
}

// a preset as the bundled presets zip holds it, so a fresh install reads its size before the zip is unpacked into the presets folder
pub(super) fn pick_bundled_preset(layout: LayoutDef) -> Result<Option<PickedLayout>, SetupError> {
    let Ok(zip_path) = config::input_overlay_zip() else {
        return Ok(None);
    };
    let (Some(json_rel), Some(sheet_rel)) = (layout.json, layout.sheet) else {
        return Ok(None);
    };
    if !zip_path.is_file() {
        return Ok(None);
    }
    let file = File::open(&zip_path)?;
    let mut zip = ZipArchive::new(file)?;
    let mut index_by_name: HashMap<String, usize> = HashMap::new();
    for i in 0..zip.len() {
        if let Ok(entry) = zip.by_index(i) {
            let key = entry.name().replace('\\', "/");
            index_by_name.entry(key).or_insert(i);
        }
    }
    let sheet_key = format!("{BUNDLE_PRESETS_ZIP_ROOT}{sheet_rel}");
    if !index_by_name.contains_key(&sheet_key) {
        return Ok(None);
    }
    let json_key = format!("{BUNDLE_PRESETS_ZIP_ROOT}{json_rel}");
    let Some(&idx) = index_by_name.get(&json_key) else {
        return Err(setup_locale::error(
            "setup.thePresetsInTheSetupHaveNoFile",
            &[("file", json_rel)],
        ));
    };
    let mut entry = zip.by_index(idx)?;
    let mut text = String::new();
    entry.read_to_string(&mut text)?;
    Ok(overlay_scene::pick_layout(
        Some(json_rel),
        Some(sheet_rel),
        |_| Some(text),
        |_| true,
    ))
}

pub(super) fn input_overlay_group_geometry(
    io: &InputOverlayState,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    content: ContentRect,
) -> (f64, f64, f64) {
    let _ = (canvas_w, canvas_h);
    let scale = overlay_scene::input_overlay_group_scale(content, overlay_scale_factor(prefs));
    let (x, y) = overlay_scene::input_overlay_corner(content, io.group_h, scale);
    (x, y, scale)
}

pub(super) fn apply_input_overlay_scene_item_geometry(
    io: &InputOverlayState,
    item: &mut Map<String, Value>,
    name: &str,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    content: ContentRect,
) {
    let (group_x, group_y, group_scale) =
        input_overlay_group_geometry(io, canvas_w, canvas_h, prefs, content);
    let mouse = name == OVERLAY_SCENE_MOUSE_SOURCE_NAME;
    let fit = if mouse { io.mouse_fit } else { io.keys_fit };
    let files = if mouse {
        io.mouse_files.as_ref()
    } else {
        io.keyboard_files.as_ref()
    };
    let source_w = files
        .map(|f| f.width)
        .unwrap_or(if mouse {
            overlay_scene::DEFAULT_MOUSE_WIDTH
        } else {
            overlay_scene::DEFAULT_KEYBOARD_WIDTH
        });
    let source_h = files
        .map(|f| f.height)
        .unwrap_or(if mouse {
            overlay_scene::DEFAULT_MOUSE_HEIGHT
        } else {
            overlay_scene::DEFAULT_KEYBOARD_HEIGHT
        });
    let scale_x = fit.scale * group_scale;
    let scale_y = fit.scale * group_scale;
    let x = group_x + fit.x * group_scale;
    let y = group_y + fit.y * group_scale;
    item.insert("align".into(), json!(5));
    item.insert("pos".into(), json!({ "x": x, "y": y }));
    item.insert("pos_rel".into(), scene_rel_pos(x, y, canvas_w, canvas_h));
    item.insert("scale".into(), json!({ "x": scale_x, "y": scale_y }));
    item.insert(
        "scale_rel".into(),
        json!({
            "x": scale_x * OVERLAY_SCENE_INPUT_OVERLAY_GROUP_REF_HEIGHT / canvas_h,
            "y": scale_y * OVERLAY_SCENE_INPUT_OVERLAY_GROUP_REF_HEIGHT / canvas_h,
        }),
    );
    item.insert("scale_ref".into(), json!({ "x": source_w, "y": source_h }));
    item.insert("bounds".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_rel".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_type".into(), json!(0));
    item.insert("bounds_align".into(), json!(0));
}

pub(super) fn apply_input_overlay_group_geometry(
    io: &InputOverlayState,
    item: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    content: ContentRect,
) {
    let (x, y, scale) = input_overlay_group_geometry(io, canvas_w, canvas_h, prefs, content);
    item.insert("align".into(), json!(5));
    item.insert("pos".into(), json!({ "x": x, "y": y }));
    item.insert("pos_rel".into(), scene_rel_pos(x, y, canvas_w, canvas_h));
    item.insert("scale".into(), json!({ "x": scale, "y": scale }));
    let scale_rel = overlay_scale_factor(prefs);
    item.insert("scale_rel".into(), json!({ "x": scale_rel, "y": scale_rel }));
    item.insert("scale_ref".into(), json!({ "x": canvas_w, "y": canvas_h }));
    item.insert("bounds".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_rel".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_type".into(), json!(0));
    item.insert("bounds_align".into(), json!(0));
    apply_overlay_transform(item, canvas_w, canvas_h, prefs, "input_overlay", io.group_w, io.group_h);
}

pub(super) fn apply_overlay_transform(
    item: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    style: &str,
    width: f64,
    height: f64,
) {
    if let Some(position) = prefs.overlay_position.get(style).and_then(Value::as_object) {
        let px = position.get("x").and_then(Value::as_f64).unwrap_or(0.0) * canvas_w;
        let py = position.get("y").and_then(Value::as_f64).unwrap_or(0.0) * canvas_h;
        item.insert("pos".into(), json!({ "x": px, "y": py }));
    }
    if prefs.overlay_flip_h {
        let cur_x = item
            .get("pos")
            .and_then(Value::as_object)
            .and_then(|p| p.get("x"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let cur_sx = item
            .get("scale")
            .and_then(Value::as_object)
            .and_then(|s| s.get("x"))
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        let cur_srx = item
            .get("scale_rel")
            .and_then(Value::as_object)
            .and_then(|s| s.get("x"))
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        if let Some(pos) = item.get_mut("pos").and_then(Value::as_object_mut) {
            pos.insert("x".into(), json!(cur_x + width * cur_sx.abs()));
        }
        if let Some(scale) = item.get_mut("scale").and_then(Value::as_object_mut) {
            scale.insert("x".into(), json!(-cur_sx));
        }
        if let Some(scale_rel) = item.get_mut("scale_rel").and_then(Value::as_object_mut) {
            scale_rel.insert("x".into(), json!(-cur_srx));
        }
    }
    let mut transform = Map::new();
    if let Some(px) = item.get("pos").and_then(|p| p.get("x")).cloned() {
        transform.insert("positionX".into(), px);
    }
    if let Some(py) = item.get("pos").and_then(|p| p.get("y")).cloned() {
        transform.insert("positionY".into(), py);
    }
    if let Some(sx) = item.get("scale").and_then(|s| s.get("x")).cloned() {
        transform.insert("scaleX".into(), sx);
    }
    if let Some(sy) = item.get("scale").and_then(|s| s.get("y")).cloned() {
        transform.insert("scaleY".into(), sy);
    }
    if let Some(al) = item.get("align").cloned() {
        transform.insert("alignment".into(), al);
    }
    transform.insert("rotation".into(), json!(0));
    let rotated = overlay_scene::rotate_transform(
        &transform,
        prefs.overlay_rotation as f64,
        width,
        height,
    );
    let x = rotated.get("positionX").and_then(Value::as_f64).unwrap_or(0.0);
    let y = rotated.get("positionY").and_then(Value::as_f64).unwrap_or(0.0);
    item.insert("rot".into(), json!(prefs.overlay_rotation));
    item.insert("pos".into(), json!({ "x": x, "y": y }));
    item.insert("pos_rel".into(), scene_rel_pos(x, y, canvas_w, canvas_h));
}

pub(super) fn apply_bongo_geometry(
    item: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    source_uuid: &str,
    content: ContentRect,
) {
    let (scale_x, scale_y) = overlay_scene::bongo_scale(content, overlay_scale_factor(prefs));
    let scale_rel_x = scale_x * OVERLAY_SCENE_BONGO_SOURCE_HEIGHT / canvas_h.max(1.0);
    let scale_rel_y = scale_y * OVERLAY_SCENE_BONGO_SOURCE_HEIGHT / canvas_h.max(1.0);
    let (x0, y0) = overlay_scene::bottom_left_corner(content, OVERLAY_SCENE_BONGO_SOURCE_HEIGHT, scale_y);
    let x = if x0.abs() < 0.001 { 0.0 } else { x0 };
    let y = if y0.abs() < 0.001 { 0.0 } else { y0 };

    item.insert("name".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_NAME));
    item.insert("source_uuid".into(), json!(source_uuid));
    item.insert("visible".into(), json!(true));
    item.insert("locked".into(), json!(false));
    item.insert("rot".into(), json!(0.0));
    item.insert(
        "scale_ref".into(),
        json!({ "x": OVERLAY_SCENE_BONGO_SOURCE_WIDTH, "y": OVERLAY_SCENE_BONGO_SOURCE_HEIGHT }),
    );
    item.insert("align".into(), json!(5));
    item.insert("bounds_type".into(), json!(0));
    item.insert("bounds_align".into(), json!(0));
    item.insert("bounds_crop".into(), json!(false));
    item.insert("crop_left".into(), json!(0));
    item.insert("crop_top".into(), json!(0));
    item.insert("crop_right".into(), json!(0));
    item.insert("crop_bottom".into(), json!(0));
    item.insert("group_item_backup".into(), json!(false));
    item.insert("pos".into(), json!({ "x": x, "y": y }));
    item.insert("pos_rel".into(), scene_rel_pos(x, y, canvas_w, canvas_h));
    item.insert("scale".into(), json!({ "x": scale_x, "y": scale_y }));
    item.insert("scale_rel".into(), json!({ "x": scale_rel_x, "y": scale_rel_y }));
    item.insert("bounds".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("bounds_rel".into(), json!({ "x": 0.0, "y": 0.0 }));
    item.insert("scale_filter".into(), json!("disable"));
    item.insert("blend_method".into(), json!("default"));
    item.insert("blend_type".into(), json!("normal"));
    item.insert("show_transition".into(), json!({ "duration": 300 }));
    item.insert("hide_transition".into(), json!({ "duration": 300 }));
    item.insert("private_settings".into(), json!({}));
    apply_overlay_transform(
        item,
        canvas_w,
        canvas_h,
        prefs,
        "bongo_cat",
        OVERLAY_SCENE_BONGO_SOURCE_WIDTH,
        OVERLAY_SCENE_BONGO_SOURCE_HEIGHT,
    );
}

pub(super) fn new_bongo_scene_item(
    item_id: i64,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    source_uuid: &str,
    content: ContentRect,
) -> Value {
    let mut item = Map::new();
    item.insert("id".into(), json!(item_id));
    apply_bongo_geometry(&mut item, canvas_w, canvas_h, prefs, source_uuid, content);
    Value::Object(item)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn ensure_bongo_scene_item(
    items: &mut Vec<Value>,
    settings: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    prefs: &Preferences,
    source_uuid: &str,
    content: ContentRect,
    keep_layout: bool,
) {
    for item_token in items.iter_mut() {
        let Some(item) = item_token.as_object_mut() else {
            continue;
        };
        if item.get("source_uuid").and_then(Value::as_str) == Some(source_uuid)
            || item.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_BONGO_SOURCE_NAME)
        {
            if !keep_layout {
                apply_bongo_geometry(item, canvas_w, canvas_h, prefs, source_uuid, content);
            }
            return;
        }
    }

    let next_id = next_scene_item_id(items);
    items.push(new_bongo_scene_item(
        next_id,
        canvas_w,
        canvas_h,
        prefs,
        source_uuid,
        content,
    ));
    let existing_counter = settings
        .get("id_counter")
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(0);
    let max_id = scene_item_ids(items).into_iter().max().unwrap_or(0);
    settings.insert("id_counter".into(), json!(existing_counter.max(max_id)));
}

