// replaykit_settings.json schema: defaults, per-field validation/coercion, normalization, read/write,
// icon helpers, auto-game-list window-token codec, and live OBS scene item helpers
use crate::config;
use crate::locales;
use crate::obs_request::{self, ObsResult};
use crate::pipe_client;
use crate::settings::{
    obs_config,
    scene_json,
};
use crate::shared::overlay_scene;
use crate::shared_values::*;
use serde_json::{Map, Value, json};
use std::thread;
use std::time::{Duration, Instant};

use super::*;

pub fn obs_result_as_json(r: &ObsResult) -> Value {
    if r.ok {
        json!({ "ok": true })
    } else {
        json!({ "ok": false, "message": r.message })
    }
}

// memory cap for the replay buffer: a peak bitrate estimate per preset tier (720p for performance,
// 1080p for the others), raised in proportion to the pixel count of the output actually recorded,
// times the buffer length; a smaller output never lowers it below the tier estimate.
pub fn scaled_rb_size_mb(preset_name: &str, replay_seconds: i32, preset: &Value) -> f64 {
    let peak_mbps = match preset_name {
        "performance" => 8.0,
        "quality" => 32.0,
        _ => 20.0,
    };
    let ref_px = if preset_name == "performance" {
        1280.0 * 720.0
    } else {
        1920.0 * 1080.0
    };
    let out_w = preset
        .get("video")
        .and_then(|v| v.get("outputWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let out_h = preset
        .get("video")
        .and_then(|v| v.get("outputHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mb_per_sec = peak_mbps * (out_w * out_h / ref_px).max(1.0) * 1.5 / 8.0;
    (mb_per_sec * replay_seconds as f64).ceil().max(32.0)
}

pub(super) fn output_name(request: &str) -> String {
    if request.contains("Record") {
        locales::message("settings.outputRecording", &[])
    } else if request.contains("VirtualCam") {
        locales::message("settings.outputVirtualCamera", &[])
    } else {
        locales::message("settings.outputReplayBuffer", &[])
    }
}

pub fn wait_obs_output_state(status_request: &str, desired_active: bool, timeout_ms: u64) -> Value {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1000));
    loop {
        let status = obs_request::invoke(status_request, None, 3000);
        if status.ok
            && let Some(active) = status
                .data
                .as_ref()
                .and_then(|d| d.get("outputActive"))
                .and_then(Value::as_bool)
            && active == desired_active
        {
            return json!({ "ok": true });
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let output = output_name(status_request);
    let warning = if desired_active {
        locales::message("settings.outputStartTimedOut", &[("output", output)])
    } else {
        locales::message("settings.outputStopTimedOut", &[("output", output)])
    };
    json!({ "ok": false, "warning": warning })
}

pub fn stop_obs_output_if_active(status_request: &str, stop_request: &str) -> Value {
    let status = obs_request::invoke(status_request, None, 3000);
    let active = status
        .data
        .as_ref()
        .and_then(|d| d.get("outputActive"))
        .and_then(Value::as_bool);
    let Some(is_active) = (if status.ok { active } else { None }) else {
        return json!({
            "ok": false,
            "wasActive": false,
            "warning": locales::message(
                "settings.outputReadStateFailed",
                &[("output", output_name(status_request)), ("error", status.message)],
            ),
        });
    };
    if !is_active {
        return json!({ "ok": true, "wasActive": false });
    }
    let stop = obs_request::invoke(stop_request, None, 8000);
    if !stop.ok {
        return json!({
            "ok": false,
            "wasActive": true,
            "warning": locales::message(
                "settings.outputStopFailed",
                &[("output", output_name(status_request)), ("error", stop.message)],
            ),
        });
    }
    let wait = wait_obs_output_state(status_request, false, 8000);
    if wait.get("ok").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": false, "wasActive": true, "warning": wait["warning"] });
    }
    json!({ "ok": true, "wasActive": true })
}

pub fn start_obs_output_if_needed(st: &Value, start_request: &str) -> Value {
    if st.get("wasActive").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": true });
    }
    let _ = pipe_client::release_obs_outputs_and_wait(1500);
    let start = obs_request::invoke(start_request, None, 8000);
    if !start.ok {
        return json!({
            "ok": false,
            "warning": locales::message(
                "settings.outputRestartFailed",
                &[("output", output_name(start_request)), ("error", start.message)],
            ),
        });
    }
    let status_req = match start_request {
        "StartRecord" => "GetRecordStatus",
        "StartReplayBuffer" => "GetReplayBufferStatus",
        "StartVirtualCam" => "GetVirtualCamStatus",
        _ => "",
    };
    if !status_req.is_empty() {
        let wait = wait_obs_output_state(status_req, true, 8000);
        if wait.get("ok").and_then(Value::as_bool) != Some(true) {
            return json!({ "ok": false, "warning": wait["warning"] });
        }
    }
    json!({ "ok": true })
}

pub fn set_video_settings_live(preset: &Value) -> ObsResult {
    obs_request::invoke("SetVideoSettings", preset.get("video"), 5000)
}

pub fn set_fractional_fps_profile(preset: &Value, warnings: &mut Vec<String>) {
    let num = preset
        .get("video")
        .and_then(|v| v.get("fpsNumerator"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let den = preset
        .get("video")
        .and_then(|v| v.get("fpsDenominator"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if num < 1 || den < 1 {
        warnings.push(locales::message("settings.obsVideoSettingsWereAppliedBut", &[]));
        return;
    }
    for (k, v) in [
        ("FPSType", "2".to_string()),
        ("FPSNum", num.to_string()),
        ("FPSDen", den.to_string()),
    ] {
        let res = obs_config::set_obs_profile_parameter_safe("Video", k, &v);
        if !res.ok {
            warnings.push(locales::message(
                "settings.obsDidNotAcceptVideoUpdate",
                &[("update", k.to_string()), ("error", res.message)],
            ));
        }
    }
}

pub fn set_replay_buffer_output_live(settings: &Value, preset: &Value) -> ObsResult {
    let existing = obs_request::invoke(
        "GetOutputSettings",
        Some(&json!({ "outputName": REPLAY_BUFFER_OUTPUT_NAME })),
        3000,
    );
    let mut output_settings = if existing.ok
        && let Some(obj) = existing
            .data
            .as_ref()
            .and_then(|d| d.get("outputSettings"))
            .and_then(Value::as_object)
    {
        obj.clone()
    } else {
        Map::new()
    };
    let clip_dir = settings
        .get("clipDir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| config::get_default_clip_dir().to_string_lossy().to_string());
    let secs = settings.get("replaySeconds").and_then(Value::as_i64).unwrap_or(0) as i32;
    let preset_name = settings.get("recordingPreset").and_then(Value::as_str).unwrap_or("");
    output_settings.insert("max_time_sec".into(), json!(secs));
    output_settings.insert("max_size_mb".into(), json!(scaled_rb_size_mb(preset_name, secs, preset)));
    output_settings.insert("directory".into(), Value::String(clip_dir.clone()));
    output_settings.insert("path".into(), Value::String(clip_dir));

    obs_request::invoke(
        "SetOutputSettings",
        Some(&json!({
            "outputName": REPLAY_BUFFER_OUTPUT_NAME,
            "outputSettings": Value::Object(output_settings),
        })),
        5000,
    )
}

pub fn get_scene_name() -> Value {
    let scenes = obs_request::invoke("GetSceneList", None, 3000);
    if !scenes.ok {
        return json!({ "ok": false, "message": scenes.message });
    }
    if let Some(cur) = scenes
        .data
        .as_ref()
        .and_then(|d| d.get("currentProgramSceneName"))
        .and_then(Value::as_str)
        && !cur.is_empty()
    {
        return json!({ "ok": true, "name": cur });
    }
    if let Some(first) = scenes
        .data
        .as_ref()
        .and_then(|d| d.get("scenes"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|s| s.get("sceneName"))
        .and_then(Value::as_str)
    {
        return json!({ "ok": true, "name": first });
    }
    json!({ "ok": false, "message": locales::message("settings.noObsSceneIsAvailable", &[]) })
}

pub fn get_scene_items(scene_name: &str) -> Value {
    let r = obs_request::invoke(
        "GetSceneItemList",
        Some(&json!({ "sceneName": scene_name })),
        3000,
    );
    if !r.ok {
        return json!({ "ok": false, "message": r.message, "items": [] });
    }
    let items = r
        .data
        .as_ref()
        .and_then(|d| d.get("sceneItems"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({ "ok": true, "items": Value::Array(items) })
}

pub fn find_scene_item(items: Option<&[Value]>, source_name: &str) -> Option<Value> {
    items?.iter().find_map(|item| {
        if item.get("sourceName").and_then(Value::as_str) == Some(source_name) {
            Some(item.clone())
        } else {
            None
        }
    })
}

pub fn set_scene_item_enabled(scene_name: &str, item: Option<&Value>, enabled: bool) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "SetSceneItemEnabled",
        Some(&json!({
            "sceneName": scene_name,
            "sceneItemId": id,
            "sceneItemEnabled": enabled,
        })),
        3000,
    );
    obs_result_as_json(&r)
}

// removes the scene-item reference, not the source; used to drop duplicate top-level overlay items
// while keeping the source alive because the overlay group still references it.
pub fn remove_scene_item(scene_name: &str, item: Option<&Value>) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "RemoveSceneItem",
        Some(&json!({
            "sceneName": scene_name,
            "sceneItemId": id,
        })),
        3000,
    );
    obs_result_as_json(&r)
}

pub fn get_settable_scene_item_transform(transform: Option<&Map<String, Value>>) -> Value {
    let mut out = Map::new();
    let Some(t) = transform else {
        return Value::Object(out);
    };
    for &key in SETTABLE_TRANSFORM_KEYS {
        if let Some(v) = t.get(key)
            && !v.is_null()
        {
            out.insert(key.to_string(), v.clone());
        }
    }
    for key in ["boundsWidth", "boundsHeight"] {
        if let Some(v) = t.get(key)
            && v.as_f64().is_some_and(|n| n > 0.0)
        {
            out.insert(key.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

pub fn set_scene_item_transform(
    scene_name: &str,
    item: Option<&Value>,
    transform: &Map<String, Value>,
) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "SetSceneItemTransform",
        Some(&json!({
            "sceneName": scene_name,
            "sceneItemId": id,
            "sceneItemTransform": get_settable_scene_item_transform(Some(transform)),
        })),
        3000,
    );
    obs_result_as_json(&r)
}

pub fn get_scene_item_transform_live(scene_name: &str, item: Option<&Value>) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true, "transform": Value::Null });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "GetSceneItemTransform",
        Some(&json!({
            "sceneName": scene_name,
            "sceneItemId": id,
        })),
        3000,
    );
    if !r.ok {
        return json!({ "ok": false, "message": r.message, "transform": Value::Null });
    }
    let transform = r
        .data
        .as_ref()
        .and_then(|d| d.get("sceneItemTransform").or(Some(d)))
        .cloned()
        .unwrap_or(Value::Null);
    json!({ "ok": true, "skipped": false, "transform": transform })
}

pub fn overlay_item_name_for_style(style: &str) -> Option<&'static str> {
    match style {
        "bongo_cat" => Some(OVERLAY_SCENE_BONGO_SOURCE_NAME),
        "input_overlay" => Some(OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME),
        _ => None,
    }
}

pub fn get_double_value(obj: Option<&Value>, key: &str, def: f64) -> f64 {
    obj.and_then(|o| o.get(key))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(def)
}

pub fn get_canvas_size_live() -> (f64, f64) {
    let mut w = 0.0;
    let mut h = 0.0;
    let r = obs_request::invoke("GetVideoSettings", None, 3000);
    if r.ok {
        w = get_double_value(r.data.as_ref(), "baseWidth", 0.0);
        h = get_double_value(r.data.as_ref(), "baseHeight", 0.0);
    }
    if w <= 0.0 || h <= 0.0 {
        w = OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH as f64;
        h = OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT as f64;
    }
    (w, h)
}

pub fn resolve_overlay_item_live() -> Option<(String, String, Value)> {
    let settings = read_settings();
    let style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("").to_string();
    let item_name = overlay_item_name_for_style(&style)?;
    let scene = get_scene_name();
    if scene.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let scene_name = scene.get("name").and_then(Value::as_str)?.to_string();
    let items = get_scene_items(&scene_name);
    let item = find_scene_item(items.get("items").and_then(Value::as_array).map(Vec::as_slice), item_name)?;
    Some((scene_name, style, item))
}

// the overlay's live rect as canvas fractions; the in-page projector seeds and polls this so it
// tracks wherever the item actually sits, including drags done in OBS itself.
pub fn get_overlay_position_live() -> Value {
    // canvas size rides along even when the item cannot be resolved (overlay off, scene not built yet)
    let (cw_init, ch_init) = get_canvas_size_live();
    let miss = json!({
        "ok": true,
        "available": false,
        "canvasWidth": cw_init,
        "canvasHeight": ch_init,
    });
    let Some((scene_name, style, item)) = resolve_overlay_item_live() else {
        return miss;
    };
    let cur = get_scene_item_transform_live(&scene_name, Some(&item));
    let Some(t) = cur.get("transform").and_then(Value::as_object) else {
        return miss;
    };
    if cur.get("ok").and_then(Value::as_bool) != Some(true) {
        return miss;
    }
    let (cw, ch) = get_canvas_size_live();
    let (x, y, w, h) = overlay_scene::rotation_rectangle(t, 0.0, 0.0);
    let settings = read_settings();
    json!({
        "ok": true,
        "available": true,
        "x": if cw > 0.0 { x / cw } else { 0.0 },
        "y": if ch > 0.0 { y / ch } else { 0.0 },
        "w": if cw > 0.0 { w / cw } else { 0.0 },
        "h": if ch > 0.0 { h / ch } else { 0.0 },
        "canvasWidth": cw,
        "canvasHeight": ch,
        "style": style,
        "scalePct": scene_json::overlay_scale_factor(Some(&settings)) * 100.0,
        "rotation": t.get("rotation").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

// which side of an axis stays put when an overlay is resized in place: -1 near edge, 1 far edge, 0 center.
// an edge touching the canvas edge wins so bottom-left bongo cat stays flush however tall it gets;
// otherwise an item in an outer third keeps to that side.
pub fn scale_anchor(start: f64, size: f64, canvas: f64) -> i32 {
    if canvas <= 0.0 || size <= 0.0 {
        return 0;
    }
    if start <= 1.0 {
        return -1;
    }
    if start + size >= canvas - 1.0 {
        return 1;
    }
    let center = start + size / 2.0;
    if center <= canvas / 3.0 {
        return -1;
    }
    if center >= canvas * 2.0 / 3.0 {
        return 1;
    }
    0
}

pub fn get_scaled_transform_from_current(
    transform: &Map<String, Value>,
    mut scale_ratio: f64,
    preset: Option<&Value>,
) -> Map<String, Value> {
    if scale_ratio <= 0.0 {
        scale_ratio = 1.0;
    }
    let (left, top, width, height) = overlay_scene::rotation_rectangle(transform, 0.0, 0.0);
    let next_width = width * scale_ratio;
    let next_height = height * scale_ratio;
    let canvas_w = preset
        .and_then(|p| p.get("video"))
        .and_then(|v| v.get("baseWidth"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let canvas_h = preset
        .and_then(|p| p.get("video"))
        .and_then(|v| v.get("baseHeight"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let moved = |start: f64, size: f64, next: f64, canvas: f64| -> f64 {
        let anchor = scale_anchor(start, size, canvas);
        if anchor < 0 {
            start
        } else if anchor > 0 {
            start + size - next
        } else {
            start + (size - next) / 2.0
        }
    };
    let next_left = moved(left, width, next_width, canvas_w);
    let next_top = moved(top, height, next_height, canvas_h);
    overlay_scene::resize_transform(transform, scale_ratio, next_left, next_top)
}

pub fn set_scene_item_scaled_from_current(
    scene_name: &str,
    item: Option<&Value>,
    scale_ratio: f64,
    preset: Option<&Value>,
) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let current = get_scene_item_transform_live(scene_name, Some(item));
    if current.get("ok").and_then(Value::as_bool) != Some(true) {
        return current;
    }
    let Some(t) = current.get("transform").and_then(Value::as_object) else {
        return json!({ "ok": false, "message": "Missing transform" });
    };
    let next = get_scaled_transform_from_current(t, scale_ratio, preset);
    set_scene_item_transform(scene_name, Some(item), &next)
}

// finds the named input as a scene item, or creates it if missing -- CreateInput can fail if a
// same-named input already exists outside this scene (OBS inputs are global), so the fallback path
// updates settings and attaches a scene item to the existing input instead of failing.
pub fn ensure_input_scene_item(
    scene_name: &str,
    name: &str,
    kind: &str,
    input_settings: &Value,
    enabled: bool,
) -> Value {
    let items = get_scene_items(scene_name);
    if items.get("ok").and_then(Value::as_bool) != Some(true) {
        return items;
    }
    if let Some(item) = find_scene_item(
        items.get("items").and_then(Value::as_array).map(Vec::as_slice),
        name,
    ) {
        let sr = obs_request::invoke(
            "SetInputSettings",
            Some(&json!({ "inputName": name, "inputSettings": input_settings, "overlay": true })),
            3000,
        );
        if !sr.ok {
            return obs_result_as_json(&sr);
        }
        let er = set_scene_item_enabled(scene_name, Some(&item), enabled);
        if er.get("ok").and_then(Value::as_bool) != Some(true) {
            return er;
        }
        return json!({ "ok": true, "item": item });
    }

    let created = obs_request::invoke(
        "CreateInput",
        Some(&json!({
            "sceneName": scene_name,
            "inputName": name,
            "inputKind": kind,
            "inputSettings": input_settings,
            "sceneItemEnabled": enabled,
        })),
        5000,
    );
    if !created.ok {
        let sr = obs_request::invoke(
            "SetInputSettings",
            Some(&json!({ "inputName": name, "inputSettings": input_settings, "overlay": true })),
            3000,
        );
        if !sr.ok {
            return obs_result_as_json(&created);
        }
        let si = obs_request::invoke(
            "CreateSceneItem",
            Some(&json!({ "sceneName": scene_name, "sourceName": name, "sceneItemEnabled": enabled })),
            5000,
        );
        if !si.ok {
            return obs_result_as_json(&created);
        }
        let id = si.data.as_ref().and_then(|d| d.get("sceneItemId")).and_then(Value::as_i64).unwrap_or(0);
        return json!({ "ok": true, "item": { "sceneItemId": id, "sourceName": name } });
    }
    let id = created
        .data
        .as_ref()
        .and_then(|d| d.get("sceneItemId"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    json!({ "ok": true, "item": { "sceneItemId": id, "sourceName": name } })
}

pub fn get_scene_item_index_value(scene_name: &str, item: Option<&Value>) -> Value {
    let Some(item) = item else {
        return json!({ "ok": false, "message": locales::message("settings.sceneItemIsMissing", &[]), "index": -1 });
    };
    if let Some(idx) = item.get("sceneItemIndex").and_then(Value::as_i64) {
        return json!({ "ok": true, "index": idx });
    }
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "GetSceneItemIndex",
        Some(&json!({ "sceneName": scene_name, "sceneItemId": id })),
        3000,
    );
    if !r.ok {
        return json!({ "ok": false, "message": r.message, "index": -1 });
    }
    let idx = r.data.as_ref().and_then(|d| d.get("sceneItemIndex")).and_then(Value::as_i64).unwrap_or(-1);
    json!({ "ok": true, "index": idx })
}

pub fn set_scene_item_index(scene_name: &str, item: Option<&Value>, index: i64) -> Value {
    let Some(item) = item else {
        return json!({ "ok": true, "skipped": true });
    };
    let id = item.get("sceneItemId").and_then(Value::as_i64).unwrap_or(0);
    let r = obs_request::invoke(
        "SetSceneItemIndex",
        Some(&json!({ "sceneName": scene_name, "sceneItemId": id, "sceneItemIndex": index.max(0) })),
        3000,
    );
    obs_result_as_json(&r)
}

// keeps Window Capture positioned directly after Display Capture in scene-item order,
// so it paints on top when both happen to be enabled during a capture-mode switch.
pub fn set_window_capture_scene_order(scene_name: &str, items: Option<&[Value]>) -> Value {
    let Some(window) = find_scene_item(items, OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME) else {
        return json!({ "ok": true, "skipped": true });
    };
    let Some(display) = find_scene_item(items, OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME) else {
        return json!({ "ok": true, "skipped": true });
    };
    let disp_idx = get_scene_item_index_value(scene_name, Some(&display));
    if disp_idx.get("ok").and_then(Value::as_bool) != Some(true) {
        return disp_idx;
    }
    let win_idx = get_scene_item_index_value(scene_name, Some(&window));
    if win_idx.get("ok").and_then(Value::as_bool) != Some(true) {
        return win_idx;
    }
    let target = (disp_idx["index"].as_i64().unwrap_or(0) + 1).max(0);
    if win_idx["index"].as_i64().unwrap_or(-1) == target {
        return json!({ "ok": true, "skipped": true });
    }
    set_scene_item_index(scene_name, Some(&window), target)
}

