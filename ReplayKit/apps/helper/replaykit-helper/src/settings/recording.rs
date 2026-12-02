// canvas sizing, recording presets, encoder selection, recordEncoder.json, and live overlay switching
use crate::config;
use crate::locales;
use crate::log;
use crate::obs_request;
use crate::pipe_client;
use crate::settings::{gpu_drivers, obs_user_ini, overlay_live, scene_json, schema};
use crate::shared::{gpu_encoder, overlay_scene, windows_env};
use crate::shared_values::*;
use crate::state::constants;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

// largest canvas side ReplayKit sets
pub const CANVAS_MAX: i32 = 4096;
pub const BONGO_INACTIVE_NAME: &str = overlay_scene::BONGO_INACTIVE_SOURCE_NAME;
pub const BONGO_SWITCHING_NAME: &str = overlay_scene::BONGO_SWITCHING_SOURCE_NAME;

pub fn get_even_dimension(value: f64) -> i32 {
    let mut n = (value.round_ties_even() as i32).clamp(2, CANVAS_MAX);
    if n % 2 != 0 {
        n -= 1;
    }
    n.max(2)
}

pub fn get_scaled_even_size(src_w: i32, src_h: i32, max_w: i32, max_h: i32) -> (i32, i32) {
    if src_w < 2 || src_h < 2 || max_w < 2 || max_h < 2 {
        return (
            OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH,
            OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT,
        );
    }
    let scale = 1.0f64.min((max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64));
    (
        get_even_dimension(src_w as f64 * scale),
        get_even_dimension(src_h as f64 * scale),
    )
}

pub fn get_primary_monitor_canvas_size() -> (bool, i32, i32) {
    match windows_env::primary_monitor() {
        None => {
            log::write("Primary monitor size detection failed: windows reported no primary monitor");
            (
                false,
                OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH,
                OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT,
            )
        }
        Some(p) if p.bounds.width >= 320 && p.bounds.height >= 240 => {
            (true, p.bounds.width, p.bounds.height)
        }
        _ => (
            false,
            OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH,
            OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT,
        ),
    }
}

// canvas-aware default for recordingScaleMode: monitors above 1080p downscale to 1080 by default,
// 1080p and below record native (nothing to downscale). only used when the settings file has no explicit value.
pub fn default_recording_scale_mode() -> &'static str {
    let (ok, _, h) = get_primary_monitor_canvas_size();
    if ok && h > 1080 { "downscale" } else { "native" }
}

// OBS-style "Output (Scaled) Resolution" list derived from the real canvas -- same scale-factor steps
// OBS's own Video settings use; width truncated to a multiple of 4, height to a multiple of 2
pub fn build_downscale_resolution_list() -> Value {
    let (_, mw, mh) = get_primary_monitor_canvas_size();
    let (bw, bh) = get_scaled_even_size(mw, mh, CANVAS_MAX, CANVAS_MAX);
    let scales = [
        1.0,
        1.25,
        1.0 / 0.75,
        1.5,
        1.0 / 0.6,
        1.75,
        2.0,
        2.25,
        2.5,
        2.75,
        3.0,
    ];
    let mut list = Vec::new();
    let mut seen = HashSet::new();
    for s in scales {
        let cw = ((bw as f64 / s) as i32) & !3;
        let ch = ((bh as f64 / s) as i32) & !1;
        if ch < schema::DOWNSCALE_HEIGHT_MIN || !seen.insert(ch) {
            continue;
        }
        list.push(json!({ "label": format!("{cw}x{ch}"), "height": ch }));
    }
    Value::Array(list)
}

pub fn resolve_preset_video_spec(
    output_height_cap: i32,
    scale_type: &str,
    fps_numerator: i32,
    fps_denominator: i32,
) -> Value {
    let (_, src_w, src_h) = get_primary_monitor_canvas_size();
    let (base_w, base_h) = get_scaled_even_size(src_w, src_h, CANVAS_MAX, CANVAS_MAX);
    let (out_w, out_h) = get_scaled_even_size(base_w, base_h, 8192, output_height_cap);
    let st = if scale_type.is_empty() {
        schema::DEFAULT_DOWNSCALE_FILTER
    } else {
        scale_type
    };
    json!({
        "video": {
            "baseWidth": base_w,
            "baseHeight": base_h,
            "outputWidth": out_w,
            "outputHeight": out_h,
            "fpsNumerator": fps_numerator,
            "fpsDenominator": fps_denominator,
        },
        "profile": [
            ["Output", "Mode", "Advanced"],
            ["AdvOut", "RecType", "Standard"],
            ["Video", "BaseCX", base_w.to_string()],
            ["Video", "BaseCY", base_h.to_string()],
            ["Video", "OutputCX", out_w.to_string()],
            ["Video", "OutputCY", out_h.to_string()],
            ["Video", "FPSType", "2"],
            ["Video", "FPSNum", fps_numerator.to_string()],
            ["Video", "FPSDen", fps_denominator.to_string()],
            ["Video", "ScaleType", st],
        ],
        "source": { "width": src_w, "height": src_h },
    })
}

pub fn output_height_cap(preset_name: &str, scale_mode: &str, downscale_height: i32) -> i32 {
    if preset_name == "performance" {
        720
    } else if scale_mode == "downscale" {
        downscale_height
    } else {
        8192
    }
}

pub fn get_preset_spec_full(
    name: &str,
    fps_numerator: i32,
    fps_denominator: i32,
    scale_mode: &str,
    downscale_height: i32,
    downscale_filter: &str,
) -> Value {
    let cap = output_height_cap(name, scale_mode, downscale_height);
    let st = if downscale_filter.is_empty() {
        schema::DEFAULT_DOWNSCALE_FILTER
    } else {
        downscale_filter
    };
    let cqp = match name {
        "performance" => 26,
        "quality" => 20,
        _ => 22,
    };
    let spec = resolve_preset_video_spec(cap, st, fps_numerator, fps_denominator);
    json!({
        "cqp": cqp,
        "video": spec["video"],
        "profile": spec["profile"],
        "source": spec["source"],
    })
}

pub fn get_preset_spec(name: &str, settings: &Value) -> Value {
    let fps_num = settings
        .get("fpsNumerator")
        .and_then(Value::as_i64)
        .or_else(|| settings.get("fps").and_then(Value::as_i64))
        .unwrap_or(schema::DEFAULT_FPS as i64) as i32;
    let fps_den = settings
        .get("fpsDenominator")
        .and_then(Value::as_i64)
        .unwrap_or(1) as i32;
    let scale_mode = settings
        .get("recordingScaleMode")
        .and_then(Value::as_str)
        .unwrap_or("native");
    let downscale_height = settings
        .get("downscaleHeight")
        .and_then(Value::as_i64)
        .unwrap_or(schema::DEFAULT_DOWNSCALE_HEIGHT as i64) as i32;
    let downscale_filter = settings
        .get("downscaleFilter")
        .and_then(Value::as_str)
        .unwrap_or(schema::DEFAULT_DOWNSCALE_FILTER);
    get_preset_spec_full(name, fps_num, fps_den, scale_mode, downscale_height, downscale_filter)
}

pub fn get_encoder_spec(settings: &Value, preset: &Value) -> Value {
    let gpu = gpu_encoder::primary_gpu();
    let codec_pref = settings
        .get("codecPreference")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_CODEC_PREFERENCE);
    let cqp = preset.get("cqp").and_then(Value::as_i64).unwrap_or(22) as i32;
    let compression_mode = settings
        .get("compressionMode")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_COMPRESSION_MODE);

    let mut choice = gpu_encoder::pick_encoder(gpu.as_ref(), codec_pref, cqp, compression_mode);
    let mut unloaded: Option<String> = None;

    if !gpu_drivers::is_available(choice.obs_encoder_id) {
        unloaded = Some(choice.label.clone());
        let mut gpus = Vec::new();
        if let Some(ref primary) = gpu {
            gpus.push(primary.clone());
        }
        for g in gpu_encoder::list_gpus() {
            if gpu.as_ref().is_none_or(|p| p.name != g.name) {
                gpus.push(g);
            }
        }
        let mut alternative = None;
        'outer: for cand_gpu in &gpus {
            for codec in [codec_pref, "h264"] {
                let cand = gpu_encoder::pick_encoder(Some(cand_gpu), codec, cqp, compression_mode);
                if cand.is_hardware() && gpu_drivers::is_available(cand.obs_encoder_id) {
                    alternative = Some(cand);
                    break 'outer;
                }
            }
        }
        choice = alternative.unwrap_or_else(|| {
            gpu_encoder::pick_encoder(None, DEFAULT_CODEC_PREFERENCE, cqp, compression_mode)
        });
    }

    let mut result = Map::new();
    result.insert("id".into(), Value::String(choice.obs_encoder_id.to_string()));
    result.insert("codec".into(), Value::String(choice.codec.to_string()));
    result.insert("label".into(), Value::String(choice.label.clone()));
    result.insert("settings".into(), Value::Object(choice.settings));

    let pref = codec_pref.trim().to_ascii_lowercase();
    if let Some(unloaded_lbl) = unloaded {
        result.insert(
            "warning".into(),
            Value::String(locales::message(
                "settings.encoderDidNotLoad",
                &[("encoder", unloaded_lbl), ("fallback", choice.label)],
            )),
        );
    } else if !pref.is_empty() && choice.codec != pref {
        result.insert(
            "warning".into(),
            Value::String(locales::message(
                "settings.codecNotSupported",
                &[("codec", pref), ("encoder", choice.label)],
            )),
        );
    }
    Value::Object(result)
}

pub fn get_current_profile_dir() -> Result<PathBuf, String> {
    let profiles_root = constants::obs_profiles_dir();
    let profile_list = obs_request::invoke("GetProfileList", None, 3000);
    let profile_name = if profile_list.ok {
        profile_list
            .data
            .as_ref()
            .and_then(|d| d.get("currentProfileName"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    } else {
        None
    };
    let folder = obs_user_ini::read("Basic", "ProfileDir").unwrap_or_default();
    let saved_profile = obs_user_ini::read("Basic", "Profile").unwrap_or_default();
    let bad_name = folder.is_empty()
        || folder == "."
        || folder == ".."
        || folder.chars().any(|c| {
            (c as u32) < 32 || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        });
    if profile_name.as_deref().is_none_or(|p| p.is_empty() || p != saved_profile) || bad_name {
        let msg = if !profile_list.message.is_empty() {
            profile_list.message
        } else {
            locales::message("settings.obsProfilePathResolvedOutsideThe", &[])
        };
        return Err(msg);
    }
    let profile_dir = profiles_root.join(&folder);
    let meta = fs::symlink_metadata(&profile_dir)
        .map_err(|_| locales::message("settings.obsProfilePathResolvedOutsideThe", &[]))?;
    let is_reparse = (meta.file_attributes() & 0x0400) != 0;
    if !profile_dir.join("basic.ini").is_file() || is_reparse {
        return Err(locales::message("settings.obsProfilePathResolvedOutsideThe", &[]));
    }
    Ok(profile_dir)
}

pub fn write_record_encoder_json(encoder: &Value) -> Value {
    match get_current_profile_dir() {
        Ok(dir) => {
            let path = dir.join("recordEncoder.json");
            let text = encoder
                .get("settings")
                .map(|s| s.to_string())
                .unwrap_or_else(|| "{}".into());
            match config::write_utf8(&path, &text) {
                Ok(()) => json!({ "ok": true, "path": path.to_string_lossy().to_string() }),
                Err(e) => json!({ "ok": false, "message": e.to_string() }),
            }
        }
        Err(msg) => json!({ "ok": false, "message": msg }),
    }
}

pub fn select_bongo_input(
    scene_name: &str,
    items: &[Value],
    input_settings: &Value,
    warnings: &mut Vec<String>,
    mut refresh: bool,
) -> Option<Value> {
    let kinds = obs_request::invoke("GetInputKindList", Some(&json!({ "unversioned": true })), 3000);
    let has_bongo = kinds.ok
        && kinds
            .data
            .as_ref()
            .and_then(|d| d.get("inputKinds"))
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some(OVERLAY_SCENE_BONGO_SOURCE_KIND)));
    if !has_bongo {
        warnings.push(locales::message("settings.bongoCatNeedsTheReplaykitObs", &[]));
        return None;
    }

    let get_kind = |name: &str| -> Result<String, String> {
        let r = obs_request::invoke("GetInputSettings", Some(&json!({ "inputName": name })), 3000);
        if !r.ok {
            return Err(locales::message("settings.couldNotSetUpBongoCat", &[("error", r.message)]));
        }
        Ok(r.data
            .as_ref()
            .and_then(|d| d.get("inputKind"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    };
    let rename = |from: &str, to: &str, warnings: &mut Vec<String>| -> bool {
        let r = obs_request::invoke(
            "SetInputName",
            Some(&json!({ "inputName": from, "newInputName": to })),
            3000,
        );
        if !r.ok {
            warnings.push(locales::message("settings.couldNotSetUpBongoCat", &[("error", r.message)]));
        }
        r.ok
    };
    let enable = |item: &Value, enabled: bool, warnings: &mut Vec<String>| -> bool {
        let r = schema::set_scene_item_enabled(scene_name, Some(item), enabled);
        if r.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = r.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message("settings.couldNotChangeBongoCatVisibility", &[("error", err)]));
            return false;
        }
        true
    };

    let mut current = schema::find_scene_item(Some(items), OVERLAY_SCENE_BONGO_SOURCE_NAME);
    let mut inactive = schema::find_scene_item(Some(items), BONGO_INACTIVE_NAME);
    let mut legacy = None;

    if let Some(ref cur) = current {
        match get_kind(OVERLAY_SCENE_BONGO_SOURCE_NAME) {
            Ok(k) if k != OVERLAY_SCENE_BONGO_SOURCE_KIND => {
                if !enable(cur, false, warnings)
                    || !rename(OVERLAY_SCENE_BONGO_SOURCE_NAME, BONGO_SWITCHING_NAME, warnings)
                {
                    return None;
                }
                legacy = current.take();
            }
            Err(e) => {
                warnings.push(e);
                return None;
            }
            _ => {}
        }
    }
    if current.is_none()
        && let Some(ref inact) = inactive
    {
        match get_kind(BONGO_INACTIVE_NAME) {
            Ok(k) if k == OVERLAY_SCENE_BONGO_SOURCE_KIND => {
                if !rename(BONGO_INACTIVE_NAME, OVERLAY_SCENE_BONGO_SOURCE_NAME, warnings) {
                    return None;
                }
                let mut promoted = inact.clone();
                if let Some(obj) = promoted.as_object_mut() {
                    obj.insert("sourceName".into(), Value::String(OVERLAY_SCENE_BONGO_SOURCE_NAME.into()));
                }
                current = Some(promoted);
                inactive = None;
                refresh = true;
            }
            Err(e) => {
                warnings.push(e);
                return None;
            }
            _ => {}
        }
    }
    if legacy.is_some() && inactive.is_none() {
        let _ = rename(BONGO_SWITCHING_NAME, BONGO_INACTIVE_NAME, warnings);
    }
    if let Some(ref inact) = inactive {
        let _ = enable(inact, false, warnings);
    }
    if current.is_none() {
        refresh = true;
        let created = obs_request::invoke(
            "CreateInput",
            Some(&json!({
                "sceneName": scene_name,
                "inputName": OVERLAY_SCENE_BONGO_SOURCE_NAME,
                "inputKind": OVERLAY_SCENE_BONGO_SOURCE_KIND,
                "inputSettings": input_settings,
                "sceneItemEnabled": true,
            })),
            5000,
        );
        if !created.ok {
            warnings.push(locales::message(
                "settings.couldNotCreateBongoCatOverlay",
                &[("error", created.message)],
            ));
            return None;
        }
        let id = created
            .data
            .as_ref()
            .and_then(|d| d.get("sceneItemId"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        current = Some(json!({ "sceneItemId": id, "sourceName": OVERLAY_SCENE_BONGO_SOURCE_NAME }));
    }
    if refresh {
        let update = obs_request::invoke(
            "SetInputSettings",
            Some(&json!({
                "inputName": OVERLAY_SCENE_BONGO_SOURCE_NAME,
                "inputSettings": input_settings,
                "overlay": true,
            })),
            3000,
        );
        if !update.ok {
            warnings.push(locales::message(
                "settings.couldNotUpdateBongoCatSettings",
                &[("error", update.message)],
            ));
        }
    }
    if let Some(ref cur) = current {
        let _ = enable(cur, true, warnings);
    }
    current
}

pub fn remove_bongo_standby(sources: &mut Vec<Value>, groups: &mut Vec<Value>) {
    let standby: Vec<(String, String)> = sources
        .iter()
        .filter_map(|s| {
            let name = s.get("name").and_then(Value::as_str)?;
            let id = s.get("id").and_then(Value::as_str).unwrap_or("");
            if (name == BONGO_INACTIVE_NAME || name == BONGO_SWITCHING_NAME)
                && scene_json::is_bongo_input_kind(id)
            {
                let uuid = s.get("uuid").and_then(Value::as_str).unwrap_or("").to_string();
                Some((name.to_string(), uuid))
            } else {
                None
            }
        })
        .collect();
    for (name, uuid) in &standby {
        for owner in sources.iter_mut().chain(groups.iter_mut()) {
            if let Some(items) = owner
                .get_mut("settings")
                .and_then(|s| s.get_mut("items"))
                .and_then(Value::as_array_mut)
            {
                items.retain(|item| {
                    let iname = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let iuuid = item.get("source_uuid").and_then(Value::as_str).unwrap_or("");
                    iname != name && (uuid.is_empty() || iuuid != uuid)
                });
            }
        }
    }
    sources.retain(|s| {
        let name = s.get("name").and_then(Value::as_str).unwrap_or("");
        let id = s.get("id").and_then(Value::as_str).unwrap_or("");
        !((name == BONGO_INACTIVE_NAME || name == BONGO_SWITCHING_NAME)
            && scene_json::is_bongo_input_kind(id))
    });
}

pub fn input_overlay_member_transform(name: &str, settings: Option<&Value>) -> Map<String, Value> {
    let fit = scene_json::input_overlay_member_fit(name, settings);
    let mut m = Map::new();
    m.insert("positionX".into(), json!(fit.x));
    m.insert("positionY".into(), json!(fit.y));
    m.insert("scaleX".into(), json!(fit.scale));
    m.insert("scaleY".into(), json!(fit.scale));
    m.insert("rotation".into(), json!(0.0));
    m.insert("alignment".into(), json!(5));
    m.insert("boundsType".into(), json!("OBS_BOUNDS_NONE"));
    m.insert("boundsAlignment".into(), json!(0));
    m.insert("cropToBounds".into(), json!(false));
    m
}

pub fn place_input_overlay_member(name: &str, settings: &Value, warnings: &mut Vec<String>) {
    let list = obs_request::invoke(
        "GetGroupSceneItemList",
        Some(&json!({ "sceneName": OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME })),
        3000,
    );
    if !list.ok {
        warnings.push(locales::message(
            "settings.couldNotReadTheOverlayGroup",
            &[("error", list.message)],
        ));
        return;
    }
    let member = list
        .data
        .as_ref()
        .and_then(|d| d.get("sceneItems"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|i| i.get("sourceName").and_then(Value::as_str) == Some(name))
        })
        .cloned();
    let Some(member) = member else { return };
    let moved = schema::set_scene_item_transform(
        OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME,
        Some(&member),
        &input_overlay_member_transform(name, Some(settings)),
    );
    if moved.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = moved.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message(
            "settings.couldNotPlaceNameError",
            &[("name", name.to_string()), ("error", err)],
        ));
    }
    if name != OVERLAY_SCENE_MOUSE_SOURCE_NAME {
        return;
    }
    let shown = schema::set_scene_item_enabled(
        OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME,
        Some(&member),
        scene_json::input_overlay_mouse_shown(Some(settings)),
    );
    if shown.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = shown.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message(
            "settings.couldNotShowOrHideName",
            &[("name", name.to_string()), ("error", err)],
        ));
    }
}

pub fn remove_input_overlay_live(
    scene_name: &str,
    items: &[Value],
    warnings: &mut Vec<String>,
) -> bool {
    let mut removed = false;
    for name in [OVERLAY_SCENE_WASD_SOURCE_NAME, OVERLAY_SCENE_MOUSE_SOURCE_NAME] {
        if !obs_request::invoke("GetInputSettings", Some(&json!({ "inputName": name })), 3000).ok {
            continue;
        }
        let r = obs_request::invoke("RemoveInput", Some(&json!({ "inputName": name })), 3000);
        if r.ok {
            removed = true;
        } else {
            warnings.push(locales::message(
                "settings.couldNotRemoveNameError",
                &[("name", name.to_string()), ("error", r.message)],
            ));
        }
    }
    if let Some(group) = schema::find_scene_item(Some(items), OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME) {
        let r = schema::remove_scene_item(scene_name, Some(&group));
        if r.get("ok").and_then(Value::as_bool) == Some(true) {
            removed = true;
        } else {
            let err = r.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message("settings.couldNotRemoveTheInputOverlay", &[("error", err)]));
        }
    }
    removed
}

pub fn remove_bongo_live(warnings: &mut Vec<String>) -> bool {
    let kinds = obs_request::invoke("GetInputKindList", Some(&json!({ "unversioned": true })), 3000);
    let legacy_loaded = !kinds.ok
        || kinds
            .data
            .as_ref()
            .and_then(|d| d.get("inputKinds"))
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|k| k.as_str() == Some(OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND))
            });
    let mut removed = false;
    for name in [
        OVERLAY_SCENE_BONGO_SOURCE_NAME,
        BONGO_INACTIVE_NAME,
        BONGO_SWITCHING_NAME,
    ] {
        let input = obs_request::invoke("GetInputSettings", Some(&json!({ "inputName": name })), 3000);
        if !input.ok {
            continue;
        }
        if input
            .data
            .as_ref()
            .and_then(|d| d.get("inputKind"))
            .and_then(Value::as_str)
            == Some(OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND)
            && legacy_loaded
        {
            continue;
        }
        let r = obs_request::invoke("RemoveInput", Some(&json!({ "inputName": name })), 3000);
        if r.ok {
            removed = true;
        } else {
            warnings.push(locales::message(
                "settings.couldNotRemoveNameError",
                &[("name", name.to_string()), ("error", r.message)],
            ));
        }
    }
    removed
}

pub fn apply_overlay_live(
    settings: &Value,
    preset: &Value,
    recreate_bongo: bool,
    rebuild_input_overlay: bool,
) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    let scene = schema::get_scene_name();
    if scene.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = scene.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "warnings": [locales::message("settings.overlaySceneLookupFailedError", &[("error", err)])],
        });
    }
    let scene_name = scene.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let items_res = schema::get_scene_items(&scene_name);
    if items_res.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = items_res.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        return json!({
            "ok": false,
            "warnings": [locales::message("settings.overlaySceneItemsFailedError", &[("error", err)])],
        });
    }
    let mut items = items_res
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let opacity = scene_json::overlay_opacity_value(Some(settings));
    let overlay_style = settings.get("overlayStyle").and_then(Value::as_str).unwrap_or("");

    let mut removed = false;
    if overlay_style != "input_overlay" || rebuild_input_overlay {
        removed |= remove_input_overlay_live(&scene_name, &items, &mut warnings);
    }
    if rebuild_input_overlay {
        for _ in 0..30 {
            let still_there = [OVERLAY_SCENE_WASD_SOURCE_NAME, OVERLAY_SCENE_MOUSE_SOURCE_NAME]
                .iter()
                .any(|n| {
                    obs_request::invoke("GetInputSettings", Some(&json!({ "inputName": n })), 3000).ok
                });
            if !still_there {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    if overlay_style != "bongo_cat" {
        removed |= remove_bongo_live(&mut warnings);
    }
    if removed {
        let after = schema::get_scene_items(&scene_name);
        if after.get("ok").and_then(Value::as_bool) == Some(true)
            && let Some(arr) = after.get("items").and_then(Value::as_array)
        {
            items = arr.clone();
        }
    }

    if schema::find_scene_item(Some(&items), OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME).is_some() {
        let strays: Vec<Value> = items
            .iter()
            .filter(|i| {
                matches!(
                    i.get("sourceName").and_then(Value::as_str),
                    Some(OVERLAY_SCENE_WASD_SOURCE_NAME) | Some(OVERLAY_SCENE_MOUSE_SOURCE_NAME)
                )
            })
            .cloned()
            .collect();
        for stray in &strays {
            let rm = schema::remove_scene_item(&scene_name, Some(stray));
            if rm.get("ok").and_then(Value::as_bool) != Some(true) {
                let sname = stray.get("sourceName").and_then(Value::as_str).unwrap_or("").to_string();
                let err = rm.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                warnings.push(locales::message(
                    "settings.couldNotRemoveADuplicateSource",
                    &[("source", sname), ("error", err)],
                ));
            }
        }
        let refreshed = schema::get_scene_items(&scene_name);
        if refreshed.get("ok").and_then(Value::as_bool) == Some(true)
            && let Some(arr) = refreshed.get("items").and_then(Value::as_array)
        {
            items = arr.clone();
        }
    }

    let bongo_enabled = overlay_style == "bongo_cat";
    let mut bongo = schema::find_scene_item(Some(&items), OVERLAY_SCENE_BONGO_SOURCE_NAME);
    if bongo_enabled {
        let bongo_src = scene_json::new_bongo_source_json(&uuid::Uuid::new_v4().to_string(), settings);
        let input_settings = bongo_src.get("settings").cloned().unwrap_or_else(|| json!({}));
        bongo = select_bongo_input(&scene_name, &items, &input_settings, &mut warnings, recreate_bongo);
    }

    let cursor_res = overlay_live::set_display_capture_cursor_live(settings);
    if cursor_res.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = cursor_res.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        warnings.push(locales::message("settings.couldNotUpdateTheDisplayCapture", &[("error", err)]));
    }

    for capture_name in [
        OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME,
        OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME,
        OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME,
    ] {
        let capture = schema::find_scene_item(Some(&items), capture_name);
        let ct = scene_json::main_capture_transform(capture_name, preset);
        let cr = schema::set_scene_item_transform(&scene_name, capture.as_ref(), &ct);
        if cr.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = cr.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message(
                "settings.couldNotFitCapturenameToCanvas",
                &[("captureName", capture_name.to_string()), ("error", err)],
            ));
        }
    }

    if bongo_enabled && let Some(ref b_item) = bongo {
        let bt = scene_json::bongo_transform(preset, Some(settings));
        let rt = schema::set_scene_item_transform(&scene_name, Some(b_item), &bt);
        if rt.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = rt.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message("settings.couldNotPositionBongoCatOverlay", &[("error", err)]));
        }
        let ro = overlay_live::apply_overlay_opacity_live(
            OVERLAY_SCENE_BONGO_SOURCE_NAME,
            opacity,
            Some(settings),
        );
        if ro.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = ro.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            warnings.push(locales::message("settings.couldNotSetBongoCatOverlay", &[("error", err)]));
        }
    }

    if overlay_style == "input_overlay" {
        let mut group = schema::find_scene_item(Some(&items), OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME);
        if let Some(ref grp) = group {
            let gt = scene_json::input_overlay_group_transform(preset, Some(settings));
            let rgt = schema::set_scene_item_transform(&scene_name, Some(grp), &gt);
            if rgt.get("ok").and_then(Value::as_bool) != Some(true) {
                let err = rgt.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                warnings.push(locales::message("settings.couldNotPositionInputOverlayGroup", &[("error", err)]));
            }
        }
        let kb_files = scene_json::input_overlay_member_files(OVERLAY_SCENE_WASD_SOURCE_NAME, Some(settings));
        let ms_files = scene_json::input_overlay_member_files(OVERLAY_SCENE_MOUSE_SOURCE_NAME, Some(settings));
        match (kb_files, ms_files) {
            (Some(kb), Some(ms))
                if !kb.sheet.is_empty()
                    && !kb.json.is_empty()
                    && !ms.sheet.is_empty()
                    && !ms.json.is_empty() =>
            {
                let entries = [
                    (OVERLAY_SCENE_WASD_SOURCE_NAME, kb.sheet, kb.json),
                    (OVERLAY_SCENE_MOUSE_SOURCE_NAME, ms.sheet, ms.json),
                ];
                for (name, img, lay) in &entries {
                    let io = scene_json::input_overlay_source_settings(img, lay);
                    if group.is_some() {
                        let s = obs_request::invoke(
                            "SetInputSettings",
                            Some(&json!({ "inputName": name, "inputSettings": io, "overlay": true })),
                            3000,
                        );
                        if !s.ok {
                            warnings.push(locales::message(
                                "settings.couldNotUpdateNameError",
                                &[("name", (*name).to_string()), ("error", s.message)],
                            ));
                        }
                        place_input_overlay_member(name, settings, &mut warnings);
                        continue;
                    }
                    let created = schema::ensure_input_scene_item(
                        &scene_name,
                        name,
                        OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND,
                        &io,
                        true,
                    );
                    if created.get("ok").and_then(Value::as_bool) != Some(true) {
                        let err = created.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                        warnings.push(locales::message(
                            "settings.couldNotCreateNameError",
                            &[("name", (*name).to_string()), ("error", err)],
                        ));
                        continue;
                    }
                    let mt = input_overlay_member_transform(name, Some(settings));
                    let rt = schema::set_scene_item_transform(&scene_name, created.get("item"), &mt);
                    if rt.get("ok").and_then(Value::as_bool) != Some(true) {
                        let err = rt.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                        warnings.push(locales::message(
                            "settings.couldNotPositionNameError",
                            &[("name", (*name).to_string()), ("error", err)],
                        ));
                    }
                }
                if group.is_none() {
                    pipe_client::send_group_input_overlay();
                    for _ in 0..30 {
                        thread::sleep(Duration::from_millis(100));
                        let grouped = schema::get_scene_items(&scene_name);
                        if grouped.get("ok").and_then(Value::as_bool) == Some(true) {
                            group = schema::find_scene_item(
                                grouped.get("items").and_then(Value::as_array).map(Vec::as_slice),
                                OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME,
                            );
                            if group.is_some() {
                                break;
                            }
                        }
                    }
                    if group.is_none() {
                        warnings.push(locales::message("settings.couldNotGroupTheWasdAnd", &[]));
                    } else if let Some(ref grp) = group {
                        if !scene_json::input_overlay_mouse_shown(Some(settings)) {
                            place_input_overlay_member(OVERLAY_SCENE_MOUSE_SOURCE_NAME, settings, &mut warnings);
                        }
                        let gt = scene_json::input_overlay_group_transform(preset, Some(settings));
                        let rgt = schema::set_scene_item_transform(&scene_name, Some(grp), &gt);
                        if rgt.get("ok").and_then(Value::as_bool) != Some(true) {
                            let err = rgt.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                            warnings.push(locales::message(
                                "settings.couldNotPositionInputOverlayGroup",
                                &[("error", err)],
                            ));
                        }
                    }
                }
                for (name, _, _) in &entries {
                    let ro = overlay_live::apply_overlay_opacity_live(name, opacity, Some(settings));
                    if ro.get("ok").and_then(Value::as_bool) != Some(true) {
                        let err = ro.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                        warnings.push(locales::message(
                            "settings.couldNotSetNameOpacityError",
                            &[("name", (*name).to_string()), ("error", err)],
                        ));
                    }
                }
            }
            _ => {
                warnings.push(locales::message("settings.inputOverlayAssetsAreMissingFrom", &[]));
            }
        }
        if let Some(ref grp) = group {
            let _ = schema::set_scene_item_enabled(&scene_name, Some(grp), true);
        }
    }

    json!({ "ok": warnings.is_empty(), "warnings": warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_dimensions_and_caps() {
        assert_eq!(get_even_dimension(1921.0), 1920);
        assert_eq!(get_even_dimension(1.0), 2);
        assert_eq!(get_even_dimension(5000.0), 4096);
        assert_eq!(get_scaled_even_size(2560, 1440, 8192, 1080), (1920, 1080));
        assert_eq!(get_scaled_even_size(1920, 1080, 8192, 720), (1280, 720));
        assert_eq!(output_height_cap("performance", "native", 1080), 720);
        assert_eq!(output_height_cap("balanced", "native", 1080), 8192);
        assert_eq!(output_height_cap("balanced", "downscale", 900), 900);
    }
}
