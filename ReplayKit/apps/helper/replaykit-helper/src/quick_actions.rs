// quick actions of the menu under the logo of the title bar: each shell page registers what it offers right now, the plugin reads the active page's list when the menu opens and adds its own, and picks go back to the plugin over the pipe
use crate::locales;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const MAX_ACTIONS: usize = 8;

fn lists() -> &'static Mutex<HashMap<String, Vec<Value>>> {
    static L: OnceLock<Mutex<HashMap<String, Vec<Value>>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

fn id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z-]{0,23}$").unwrap())
}

fn icon_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z]+/[a-z0-9-]{1,40}$").unwrap())
}

// the pages that run in the shell browser, the only ones that keep a list here
pub fn is_page_view(view: &str) -> bool {
    matches!(view, "home" | "clips" | "settings" | "setup")
}

// the native views of the plugin can be picked from too, but their actions are the plugin's own
pub fn is_view(view: &str) -> bool {
    is_page_view(view) || matches!(view, "projector" | "obs-settings")
}

pub fn is_id(id: &str) -> bool {
    id_re().is_match(id)
}

// what a page offers, checked field by field; ok false and a message when any of it is invalid, and the list kept before stays
pub fn set(view: &str, body: &str) -> Value {
    if !is_page_view(view) {
        return json!({ "ok": false, "message": locales::message("helper.unknownView", &[]) });
    }
    let parsed: Value = match serde_json::from_str(if body.is_empty() { "{}" } else { body }) {
        Ok(v @ Value::Object(_)) => v,
        _ => return json!({ "ok": false, "message": locales::message("helper.badJson", &[]) }),
    };
    let actions = parsed
        .get("actions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if actions.len() > MAX_ACTIONS {
        return json!({ "ok": false, "message": locales::message("helper.tooManyActions", &[]) });
    }
    let mut clean = Vec::with_capacity(actions.len());
    for token in actions {
        let Some(o) = token.as_object() else {
            return json!({ "ok": false, "message": locales::message("helper.badAction", &[]) });
        };
        let id = o.get("id").and_then(Value::as_str).unwrap_or("");
        let label = o.get("label").and_then(Value::as_str).unwrap_or("").trim();
        let icon = o.get("icon").and_then(Value::as_str).unwrap_or("");
        let disabled = o.get("disabled").and_then(Value::as_bool).unwrap_or(false);
        if !is_id(id)
            || label.is_empty()
            || label.chars().count() > 40
            || (!icon.is_empty() && !icon_re().is_match(icon))
        {
            return json!({ "ok": false, "message": locales::message("helper.badAction", &[]) });
        }
        clean.push(json!({
            "id": id,
            "label": label,
            "icon": icon,
            "disabled": disabled,
        }));
    }
    lists().lock().unwrap_or_else(|e| e.into_inner()).insert(view.to_string(), clean);
    json!({ "ok": true })
}

pub fn get(view: &str) -> Vec<Value> {
    lists()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(view)
        .cloned()
        .unwrap_or_default()
}
