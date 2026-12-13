// splice user prefs into bundled obs config files (basic.ini, recordencoder.json, scenes json, user.ini, global.ini)
use crate::display;
use crate::error::SetupError;
use crate::prefs::Preferences;
use crate::setup_locale;
use replaykit_shared::audio_volume;
use replaykit_shared::overlay_scene::{self};
use replaykit_shared::values::*;
use replaykit_shared::windows_env;
use serde_json::{Map, Value, json};
use std::collections::HashSet;

use super::*;
use super::ini::*;
use super::overlays::*;

pub(super) fn entry_basename(entry: &Map<String, Value>) -> String {
    let path = entry
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace('\\', "/");
    path.rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub(super) fn is_replaykit_entry(entry: &Map<String, Value>) -> bool {
    entry_basename(entry) == REPLAYKIT_SCRIPT_NAME
}

// the plugin does everything replaykit.lua did, so the script entry obs would load it through goes; the upload hotkey binding the script kept in its settings moves to the module key of the plugin first, unless that already has one
pub fn retire_replaykit_script_entry(data: &mut Map<String, Value>) -> bool {
    let Some(modules) = data.get_mut("modules").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut extracted_hotkey: Option<Value> = None;
    let mut removed_any = false;
    let has_own_hotkey = modules
        .get(OVERLAY_SCENE_SCENE_MODULE_KEY)
        .and_then(Value::as_object)
        .and_then(|m| m.get(OVERLAY_SCENE_UPLOAD_HOTKEY_KEY))
        .and_then(Value::as_array)
        .is_some();

    if let Some(scripts) = modules.get_mut("scripts-tool").and_then(Value::as_array_mut) {
        let mut kept = Vec::with_capacity(scripts.len());
        for item in scripts.drain(..) {
            if let Some(entry) = item.as_object()
                && is_replaykit_entry(entry)
            {
                removed_any = true;
                if !has_own_hotkey
                    && extracted_hotkey.is_none()
                    && let Some(hk) = entry
                        .get("settings")
                        .and_then(Value::as_object)
                        .and_then(|s| s.get("hotkey"))
                        .and_then(Value::as_array)
                    && !hk.is_empty()
                {
                    extracted_hotkey = Some(Value::Array(hk.clone()));
                }
                continue;
            }
            kept.push(item);
        }
        *scripts = kept;
    }

    if !removed_any {
        return false;
    }
    if let Some(hk) = extracted_hotkey {
        let own = modules
            .entry(OVERLAY_SCENE_SCENE_MODULE_KEY.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !own.is_object() {
            *own = Value::Object(Map::new());
        }
        if let Some(m) = own.as_object_mut() {
            m.insert(OVERLAY_SCENE_UPLOAD_HOTKEY_KEY.into(), hk);
        }
    }
    true
}

// fit a scene item to canvas (obs ctrl+f equivalent). sourceW/H zero -> bounds-based fallback for sources without known dimensions (game capture, no display detected).
pub(super) fn fit_scene_item_to_canvas(
    item: &mut Map<String, Value>,
    canvas_w: f64,
    canvas_h: f64,
    source_w: i32,
    source_h: i32,
) {
    if source_w > 0 && source_h > 0 {
        // explicit-scale path: compute scale + centered pos. modern obs prefers pos_rel/bounds_rel (canvas-relative) over absolute pos/bounds, so we set both.
        let scale = (canvas_w / source_w as f64).min(canvas_h / source_h as f64);
        let scaled_w = source_w as f64 * scale;
        let scaled_h = source_h as f64 * scale;
        let pos_x = (canvas_w - scaled_w) / 2.0;
        let pos_y = (canvas_h - scaled_h) / 2.0;

        item.insert("align".into(), json!(5)); // obs_align_left | obs_align_top -- pos is top-left
        item.insert("pos".into(), json!({ "x": pos_x, "y": pos_y }));
        item.insert(
            "pos_rel".into(),
            json!({
                "x": (pos_x - canvas_w / 2.0) / (canvas_h / 2.0),
                "y": (pos_y - canvas_h / 2.0) / (canvas_h / 2.0),
            }),
        );
        item.insert("scale".into(), json!({ "x": scale, "y": scale }));
        item.insert("scale_rel".into(), json!({ "x": 1.0, "y": 1.0 }));
        item.insert("scale_ref".into(), json!({ "x": source_w as f64, "y": source_h as f64 }));
        item.insert("bounds".into(), json!({ "x": 0.0, "y": 0.0 }));
        item.insert("bounds_rel".into(), json!({ "x": 0.0, "y": 0.0 }));
        item.insert("bounds_type".into(), json!(0));
        item.insert("bounds_align".into(), json!(0));
    } else {
        // bounds-based fit. also clears bounds_rel so the bounds actualy take effect.
        item.insert("align".into(), json!(5));
        item.insert("pos".into(), json!({ "x": 0.0, "y": 0.0 }));
        item.insert("pos_rel".into(), json!({ "x": -canvas_w / canvas_h, "y": -1.0 }));
        item.insert("bounds".into(), json!({ "x": canvas_w, "y": canvas_h }));
        item.insert("bounds_rel".into(), json!({ "x": 2.0 * canvas_w / canvas_h, "y": 2.0 }));
        item.insert("bounds_type".into(), json!(OBS_BOUNDS_SCALE_INNER));
        item.insert("bounds_align".into(), json!(0));
    }
}

// (basecx, basecy) that the selected preset writes into basic.ini.
pub(super) fn canvas_size(prefs: &Preferences) -> Result<(i32, i32), SetupError> {
    let video = preset_video_ini(prefs)?;
    let w = video.get("BaseCX").and_then(|s| s.parse::<i32>().ok()).unwrap_or(1920);
    let h = video.get("BaseCY").and_then(|s| s.parse::<i32>().ok()).unwrap_or(1080);
    Ok((w, h))
}

// re-root one io.overlay_image / io.layout_file under the installs preset folder. non-preset paths are left alone.

pub(super) fn apply_audio_mixers(source: &mut Map<String, Value>) {
    if !runtime_flag("recordingSeparateAudioTracks", DEFAULT_RECORDING_SEPARATE_AUDIO_TRACKS) {
        return;
    }
    apply_separate_track_mixers(source);
}

// puts one of the three recording audio sources on its own track whatever the setting says, and returns whether that changed anything; the defaults migration uses it on the scene of an install that already exists
pub fn apply_separate_track_mixers(source: &mut Map<String, Value>) -> bool {
    let mixers: i64 = match source.get("name").and_then(Value::as_str) {
        Some(n) if n == OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME => 1 | 2,
        Some(n) if n == OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME => 1 | 4,
        Some(n) if n == OVERLAY_SCENE_MIC_SOURCE_NAME => 1 | 8,
        _ => return false,
    };
    let changed = source.get("mixers").and_then(Value::as_i64) != Some(mixers);
    source.insert("mixers".into(), json!(mixers));
    changed
}

pub(super) fn window_capture_input_settings(prefs: &Preferences) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("window".into(), json!(prefs.screenshare_game_window));
    m.insert("method".into(), json!(2));
    m.insert("priority".into(), json!(0));
    m.insert("cursor".into(), json!(cursor_setting("showCursorWindowCapture")));
    m.insert("client_area".into(), json!(true));
    m.insert("compatibility".into(), json!(false));
    m.insert("force_sdr".into(), json!(false));
    m.insert("capture_audio".into(), json!(false));
    m
}

pub(super) fn new_window_capture_source(prefs: &Preferences) -> Map<String, Value> {
    let mut source = Map::new();
    overlay_scene::set_source_fields(
        &mut source,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND,
        Some(Value::Object(window_capture_input_settings(prefs))),
        true,
    );
    source
}

pub(super) fn ensure_window_capture_source(sources: &mut Vec<Value>, prefs: &Preferences) {
    for src_token in sources.iter_mut() {
        let Some(src) = src_token.as_object_mut() else {
            continue;
        };
        if src.get("uuid").and_then(Value::as_str) == Some(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID)
            || src.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME)
        {
            src.insert("name".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME));
            src.insert("uuid".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID));
            src.insert("id".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND));
            src.insert("versioned_id".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND));
            src.insert("enabled".into(), json!(true));
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(settings) = settings_val.as_object_mut() {
                for (k, v) in window_capture_input_settings(prefs) {
                    settings.insert(k, v);
                }
            }
            return;
        }
    }
    sources.push(Value::Object(new_window_capture_source(prefs)));
}

pub(super) fn scene_item_ids(items: &[Value]) -> HashSet<i64> {
    let mut ids = HashSet::new();
    for item in items.iter().filter_map(Value::as_object) {
        if let Some(id) = item.get("id").and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        }) {
            ids.insert(id);
        }
    }
    ids
}

pub(super) fn next_scene_item_id(items: &[Value]) -> i64 {
    let used = scene_item_ids(items);
    let mut candidate = BONGO_CAT_ITEM_ID;
    while used.contains(&candidate) {
        candidate += 1;
    }
    candidate
}

pub(super) fn move_scene_item_after(items: &mut Vec<Value>, target_name: &str, after_name: &str) {
    let Some(pos) = items
        .iter()
        .position(|v| v.as_object().and_then(|o| o.get("name")).and_then(Value::as_str) == Some(target_name))
    else {
        return;
    };
    let target = items.remove(pos);
    let insert_at = items
        .iter()
        .position(|v| v.as_object().and_then(|o| o.get("name")).and_then(Value::as_str) == Some(after_name))
        .map(|i| i + 1)
        .unwrap_or(0);
    items.insert(insert_at, target);
}

pub(super) fn new_capture_scene_item(
    source_name: &str,
    source_uuid: &str,
    item_id: i64,
    canvas_w: f64,
    canvas_h: f64,
    visible: bool,
) -> Value {
    let mut item = Map::new();
    item.insert("name".into(), json!(source_name));
    item.insert("source_uuid".into(), json!(source_uuid));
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
    item.insert("id".into(), json!(item_id));
    item.insert("group_item_backup".into(), json!(false));
    item.insert("scale_filter".into(), json!("disable"));
    item.insert("blend_method".into(), json!("default"));
    item.insert("blend_type".into(), json!("normal"));
    item.insert("show_transition".into(), json!({ "duration": 300 }));
    item.insert("hide_transition".into(), json!({ "duration": 300 }));
    item.insert("private_settings".into(), json!({}));
    fit_scene_item_to_canvas(&mut item, canvas_w, canvas_h, 0, 0);
    Value::Object(item)
}


pub(super) fn game_capture_input_settings() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("capture_audio".into(), json!(false));
    m.insert("hook_rate".into(), json!(GAME_CAPTURE_HOOK_RATE_FAST));
    m.insert("limit_framerate".into(), json!(true));
    m.insert("capture_cursor".into(), json!(cursor_setting("showCursorGameCapture")));
    m.insert("capture_overlays".into(), json!(false));
    m.insert("anti_cheat_hook".into(), json!(true));
    m.insert("capture_mode".into(), json!("any_fullscreen"));
    m.insert("window".into(), json!(""));
    m
}

pub(super) fn apply_game_capture_defaults(source: &mut Map<String, Value>) {
    if source.get("id").and_then(Value::as_str) != Some(OVERLAY_SCENE_GAME_CAPTURE_SOURCE_KIND)
        && source.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME)
    {
        return;
    }
    let settings_val = source
        .entry("settings".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !settings_val.is_object() {
        *settings_val = Value::Object(Map::new());
    }
    if let Some(settings) = settings_val.as_object_mut() {
        for (k, v) in game_capture_input_settings() {
            settings.insert(k, v);
        }
    }
}

pub(super) fn apply_desktop_audio_exclusions(source: &mut Map<String, Value>) {
    if source.get("id").and_then(Value::as_str) != Some("audio_capture")
        || source.get("name").and_then(Value::as_str) != Some(OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME)
    {
        return;
    }
    let settings_val = source
        .entry("settings".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !settings_val.is_object() {
        *settings_val = Value::Object(Map::new());
    }
    if let Some(settings) = settings_val.as_object_mut() {
        settings.insert("mode".into(), json!("session"));
        let list: Vec<Value> = DESKTOP_EXCLUSIONS_PROGRAMS
            .iter()
            .map(|&name| json!({ "value": name }))
            .collect();
        settings.insert("executable_list".into(), Value::Array(list));
        settings.insert("exclude".into(), json!(true));
    }
}

// apply user prefs to the scenes file: mic device, display id, selected overlay, display + game capture fit-to-canvas, and the retired replaykit.lua script entry removed. the scene of an existing install keeps the layout of the overlay items it already has, since obs holds where they were put and sized and the installer has nothing newer about the overlay than the settings that layout came from; only items it adds are laid out here
pub fn apply_scenes_json(
    text: &str,
    prefs: &Preferences,
    user_scene: bool,
) -> Result<String, SetupError> {
    let mut root: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
    let Some(data) = root.as_object_mut() else {
        return Err(setup_locale::error("setup.sceneFileInvalid", &[]));
    };

    let mut sources = data
        .remove("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let mut groups = data
        .remove("groups")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    // remove standby bongo sources
    let standby: Vec<(String, String)> = sources
        .iter()
        .filter_map(Value::as_object)
        .filter(|s| {
            let name = s.get("name").and_then(Value::as_str).unwrap_or("");
            let id = s.get("id").and_then(Value::as_str).unwrap_or("");
            (name == overlay_scene::BONGO_INACTIVE_SOURCE_NAME
                || name == overlay_scene::BONGO_SWITCHING_SOURCE_NAME)
                && (id == OVERLAY_SCENE_BONGO_SOURCE_KIND || id == OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND)
        })
        .map(|s| {
            (
                s.get("uuid").and_then(Value::as_str).unwrap_or("").to_string(),
                s.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            )
        })
        .collect();
    if !standby.is_empty() {
        for owner in sources.iter_mut().chain(groups.iter_mut()) {
            if let Some(children) = owner
                .as_object_mut()
                .and_then(|o| o.get_mut("settings"))
                .and_then(Value::as_object_mut)
                .and_then(|s| s.get_mut("items"))
                .and_then(Value::as_array_mut)
            {
                children.retain(|child| {
                    let Some(c) = child.as_object() else {
                        return true;
                    };
                    let cname = c.get("name").and_then(Value::as_str).unwrap_or("");
                    let cuuid = c.get("source_uuid").and_then(Value::as_str).unwrap_or("");
                    !standby
                        .iter()
                        .any(|(su, sn)| cname == sn || (!su.is_empty() && cuuid == su))
                });
            }
        }
        sources.retain(|src| {
            let Some(s) = src.as_object() else {
                return true;
            };
            let sname = s.get("name").and_then(Value::as_str).unwrap_or("");
            let sid = s.get("id").and_then(Value::as_str).unwrap_or("");
            !((sname == overlay_scene::BONGO_INACTIVE_SOURCE_NAME
                || sname == overlay_scene::BONGO_SWITCHING_SOURCE_NAME)
                && (sid == OVERLAY_SCENE_BONGO_SOURCE_KIND || sid == OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND))
        });
    }

    let primary = display::primary_display();
    let (canvas_w_i, canvas_h_i) = canvas_size(prefs)?;
    let canvas_w = canvas_w_i as f64;
    let canvas_h = canvas_h_i as f64;
    let overlay_style = selected_overlay_style(prefs);
    let use_input_overlay = overlay_style == "input_overlay";
    let use_bongo_cat = overlay_style == "bongo_cat";
    let use_motion_blur = prefs.motion_blur_enabled;
    let motion_blur_strength = prefs.motion_blur_strength;
    let overlay_uuids = collect_overlay_uuids(&sources);
    let overlay_group_names = collect_overlay_group_names(&sources, &groups);
    let io_state = read_input_overlay_layout()?;

    if !use_input_overlay {
        remove_sources_by_uuid_or_id(&mut sources, &overlay_uuids, OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND);
        groups.retain(|g| {
            let Some(go) = g.as_object() else {
                return false;
            };
            let name_match = go
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| overlay_group_names.contains(n));
            !name_match && !is_input_overlay_group(go, &overlay_uuids)
        });
    }

    let bongo_uuid = if use_bongo_cat {
        Some(ensure_bongo_source(&mut sources, prefs))
    } else {
        remove_bongo_sources(&mut sources);
        None
    };
    ensure_window_capture_source(&mut sources, prefs);

    let primary_w = primary.as_ref().map(|d| d.width).unwrap_or(0);
    let primary_h = primary.as_ref().map(|d| d.height).unwrap_or(0);
    let overlay_content = overlay_scene::content(canvas_w, canvas_h, primary_w as f64, primary_h as f64);

    for src_token in sources.iter_mut() {
        let Some(src) = src_token.as_object_mut() else {
            continue;
        };
        let sid = src
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if sid == MIC_SOURCE_ID {
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(m) = settings_val.as_object_mut() {
                m.insert("device_id".into(), json!(prefs.microphone_device_id));
            }
        } else if sid == OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_KIND
            && let Some(ref prim) = primary
        {
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(mon_settings) = settings_val.as_object_mut() {
                // the Display setting: "primary" or the monitor_id of one display, which the capture script keeps the source on; a chosen display that is not connected now leaves the primary showing until it is back
                let wanted = runtime_string("captureDisplay", "primary");
                let chosen = if wanted == "primary" {
                    None
                } else {
                    display::list_displays()
                        .into_iter()
                        .find(|d| d.device_id.eq_ignore_ascii_case(&wanted))
                };
                let mon_id = chosen
                    .as_ref()
                    .map(|d| d.device_id.as_str())
                    .unwrap_or(&prim.device_id);
                mon_settings.insert("monitor_id".into(), json!(mon_id));
                mon_settings.insert(OVERLAY_SCENE_WANTED_MONITOR_KEY.into(), json!(wanted));
                mon_settings.insert(
                    "capture_cursor".into(),
                    json!(cursor_setting("showCursorDisplayCapture")),
                );
                if let Some(method) = windows_env::display_capture_default(Some(mon_settings)) {
                    mon_settings.insert(windows_env::CAPTURE_METHOD_KEY.into(), json!(method));
                }
            }
        }

        apply_game_capture_defaults(src);
        if src.get("name").and_then(Value::as_str) == Some(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME) {
            src.insert("id".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND));
            src.insert("versioned_id".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND));
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            if let Some(wc) = settings_val.as_object_mut() {
                for (k, v) in window_capture_input_settings(prefs) {
                    wc.insert(k, v);
                }
            }
        }
        apply_desktop_audio_exclusions(src);
        apply_audio_mixers(src);
        audio_volume::repair_source(src);

        let src_name = src.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        if overlay_scene::motion_blur_filter_uuid(&src_name).is_some() {
            if use_motion_blur {
                apply_motion_blur_filter(src, true, motion_blur_strength);
            } else {
                remove_motion_blur_filter(src);
            }
        }

        if sid == OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND {
            src.insert("enabled".into(), json!(use_input_overlay));
            resolve_overlay_paths(src);
            if use_input_overlay {
                apply_overlay_opacity_filter(src, prefs);
            } else {
                remove_overlay_opacity_filter(src);
            }
        } else if sid == OVERLAY_SCENE_BONGO_SOURCE_KIND
            || sid == OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND
            || src_name == OVERLAY_SCENE_BONGO_SOURCE_NAME
        {
            if use_bongo_cat {
                apply_overlay_opacity_filter(src, prefs);
            }
        } else if sid == "scene" {
            let settings_val = src
                .entry("settings".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !settings_val.is_object() {
                *settings_val = Value::Object(Map::new());
            }
            let settings = settings_val.as_object_mut().unwrap();
            let items = settings
                .remove("items")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let mut kept_items = Vec::new();
            let mode = if prefs.screenshare_capture_mode.is_empty() {
                "hybrid_auto"
            } else {
                prefs.screenshare_capture_mode.as_str()
            };
            let mut found_window_capture = false;

            for mut item_token in items {
                let Some(item) = item_token.as_object_mut() else {
                    continue;
                };
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let item_su = item
                    .get("source_uuid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                // match the overlay scene item by source_uuid so renaming the source doesnt break the toggle.
                if overlay_uuids.contains(&item_su) {
                    if use_input_overlay {
                        item.insert("visible".into(), json!(true));
                        if !user_scene {
                            apply_input_overlay_scene_item_geometry(
                                &io_state,
                                item,
                                &name,
                                canvas_w,
                                canvas_h,
                                prefs,
                                overlay_content,
                            );
                        }
                        kept_items.push(item_token);
                    }
                    continue;
                }
                // group-style structure: hide/show by group name (groups dont expose source_uuid here).
                if overlay_group_names.contains(&name) {
                    if use_input_overlay {
                        item.insert("visible".into(), json!(true));
                        if !user_scene {
                            apply_input_overlay_group_geometry(
                                &io_state,
                                item,
                                canvas_w,
                                canvas_h,
                                prefs,
                                overlay_content,
                            );
                        }
                        kept_items.push(item_token);
                    }
                    continue;
                }
                if bongo_uuid.as_deref() == Some(item_su.as_str())
                    || item_su == OVERLAY_SCENE_BONGO_SOURCE_UUID
                    || name == OVERLAY_SCENE_BONGO_SOURCE_NAME
                {
                    if use_bongo_cat
                        && let Some(ref bu) = bongo_uuid
                    {
                        if user_scene {
                            item.insert("name".into(), json!(OVERLAY_SCENE_BONGO_SOURCE_NAME));
                            item.insert("source_uuid".into(), json!(bu));
                            item.insert("visible".into(), json!(true));
                        } else {
                            apply_bongo_geometry(item, canvas_w, canvas_h, prefs, bu, overlay_content);
                        }
                        kept_items.push(item_token);
                    }
                    continue;
                }
                if name == OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME {
                    item.insert("visible".into(), json!(mode == "hybrid_auto" || mode == "desktop"));
                    fit_scene_item_to_canvas(item, canvas_w, canvas_h, primary_w, primary_h);
                } else if name == OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME {
                    found_window_capture = true;
                    item.insert("source_uuid".into(), json!(OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID));
                    item.insert("visible".into(), json!(mode == "game_window"));
                    fit_scene_item_to_canvas(item, canvas_w, canvas_h, 0, 0);
                } else if name == OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME {
                    item.insert("visible".into(), json!(mode == "game_auto"));
                    // game capture has no install-time source dims -- bounds-based fit lets obs scale at runtime.
                    fit_scene_item_to_canvas(item, canvas_w, canvas_h, 0, 0);
                }
                kept_items.push(item_token);
            }

            if !found_window_capture {
                let window_item = new_capture_scene_item(
                    OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
                    OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID,
                    next_scene_item_id(&kept_items),
                    canvas_w,
                    canvas_h,
                    mode == "game_window",
                );
                let insert_at = kept_items
                    .iter()
                    .position(|v| {
                        v.as_object()
                            .and_then(|o| o.get("name"))
                            .and_then(Value::as_str)
                            == Some(OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME)
                    })
                    .map(|i| i + 1)
                    .unwrap_or(0);
                kept_items.insert(insert_at, window_item);
                let existing_counter = settings
                    .get("id_counter")
                    .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                    .unwrap_or(0);
                let max_id = scene_item_ids(&kept_items).into_iter().max().unwrap_or(0);
                settings.insert("id_counter".into(), json!(existing_counter.max(max_id)));
            }
            move_scene_item_after(
                &mut kept_items,
                OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
                OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
            );

            if use_bongo_cat
                && let Some(ref bu) = bongo_uuid
            {
                ensure_bongo_scene_item(
                    &mut kept_items,
                    settings,
                    canvas_w,
                    canvas_h,
                    prefs,
                    bu,
                    overlay_content,
                    user_scene,
                );
            }
            settings.insert("items".into(), Value::Array(kept_items));
        }
    }

    data.insert("sources".into(), Value::Array(sources));
    data.insert("groups".into(), Value::Array(groups));
    retire_replaykit_script_entry(data);
    to_indented4(&root)
}

// the four-space indent the file is written with; serde_json::to_string_pretty would use two
