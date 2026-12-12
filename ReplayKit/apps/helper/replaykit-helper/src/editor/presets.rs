// looks saved in the clip editor apart from any clip, the style of a subtitle row and the look of the video, each a list the user names and orders; the editor checks a look again before using it, so this keeps only the shape and size of each in bounds
use crate::editor::limits;
use crate::locales;
use crate::log;
use crate::shared_values::STATE_LAYOUT_EDITOR_PRESETS_FILE;
use crate::storage::file_util;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::OnceLock;

const MAX_PRESETS: usize = limits::PRESETS_MAX;
const MAX_DATA_BYTES: usize = 16 * 1024;
const KINDS: &[&str] = &["subtitle", "video"];

fn id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z0-9_-]{1,40}\z").unwrap())
}

fn store_path() -> PathBuf {
    file_util::state_file_path(STATE_LAYOUT_EDITOR_PRESETS_FILE)
}

fn fail(msg: String) -> Value {
    json!({ "ok": false, "message": msg })
}

fn clean_preset(token: &Value, ids: &mut HashSet<String>) -> Option<Value> {
    let p = token.as_object()?;
    let data = p.get("data")?.as_object()?;
    let id = p.get("id")?.as_str()?;
    let raw_name = p.get("name")?.as_str()?;
    let name: String = raw_name.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string();
    if !id_re().is_match(id) || !ids.insert(id.to_string()) {
        return None;
    }
    if name.is_empty() || name.chars().count() > limits::PRESET_NAME_MAX {
        return None;
    }
    let data_val = Value::Object(data.clone());
    let serialized = serde_json::to_string(&data_val).ok()?;
    if serialized.len() > MAX_DATA_BYTES {
        return None;
    }
    Some(json!({
        "id": id,
        "name": name,
        "data": data_val,
    }))
}

fn clean_list(val: Option<&Value>) -> Vec<Value> {
    let mut ids = HashSet::new();
    let mut kept = Vec::new();
    if let Some(items) = val.and_then(Value::as_array) {
        for item in items.iter().take(MAX_PRESETS) {
            if let Some(p) = clean_preset(item, &mut ids) {
                kept.push(p);
            }
        }
    }
    kept
}

pub fn list() -> Value {
    match file_util::clip_store_read(&store_path(), 0, |db| {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(true));
        for &kind in KINDS {
            obj.insert(kind.into(), Value::Array(clean_list(db.get(kind))));
        }
        Ok(Value::Object(obj))
    }) {
        Ok(v) => v,
        Err(e) => {
            log::write(&format!("EditorPresets.List: {e}"));
            fail(locales::message("editor.thePresetsCouldNotBeRead", &[]))
        }
    }
}

pub fn save(kind: &str, body: &str) -> Value {
    if !KINDS.contains(&kind) {
        return fail(locales::message("editor.unknownKindOfPreset", &[]));
    }
    let parsed: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return fail(locales::message("editor.badPresets", &[])),
    };
    let Some(list_arr) = parsed.get("presets").and_then(Value::as_array) else {
        return fail(locales::message("editor.badPresets", &[]));
    };
    if list_arr.len() > MAX_PRESETS {
        return fail(locales::message("editor.tooManyPresets", &[]));
    }
    let kept = clean_list(Some(&Value::Array(list_arr.clone())));
    if kept.len() != list_arr.len() {
        return fail(locales::message("editor.badPresets", &[]));
    }
    if let Err(e) = file_util::clip_store_update(&store_path(), 0, |db| {
        db.insert(kind.to_string(), Value::Array(kept.clone()));
        Ok(true)
    }) {
        log::write(&format!("EditorPresets.Save: {e}"));
        return fail(locales::message("editor.thePresetsCouldNotBeSaved", &[]));
    }
    list()
}
