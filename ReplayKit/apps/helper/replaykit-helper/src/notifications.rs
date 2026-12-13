// the notification list behind the bell in the Clips / OBS / Settings title bars. one flat newest-first list, persisted so an unread item survives an OBS restart -- which matters most for update notices. items carry a stable key so repeated checks update the existing entry instead of stacking duplicates.
use crate::config;
use crate::locales;
use crate::log;
use crate::pipe_client;
use crate::shared::state_layout;
use crate::shared_values::STATE_LAYOUT_NOTIFICATIONS_FILE;
use chrono::Utc;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const MAX_STORED: usize = 50;

fn gate() -> &'static Mutex<()> {
    static G: OnceLock<Mutex<()>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(()))
}

fn store_path() -> PathBuf {
    state_layout::resolve(&config::get_replaykit_root(), STATE_LAYOUT_NOTIFICATIONS_FILE)
}

fn read_items() -> Vec<Value> {
    let path = store_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let Ok(parsed) = serde_json::from_str::<Value>(clean) else {
        // unreadable or corrupt: start clean rather than wedging the bell forever
        log::write("Notifications store could not be read: invalid json");
        return Vec::new();
    };
    let raw = match parsed {
        Value::Array(a) => a,
        Value::Object(ref m) => m
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => return Vec::new(),
    };
    raw.into_iter()
        .filter(|item| {
            let Some(o) = item.as_object() else {
                return false;
            };
            o.get("id").is_some_and(Value::is_string)
                && o.get("read").is_none_or(Value::is_boolean)
                && o.get("key").is_none_or(Value::is_string)
        })
        .collect()
}

fn write_items(items: &[Value]) {
    let path = store_path();
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let body = serde_json::to_string_pretty(&json!({ "items": items })).unwrap_or_else(|_| "{\"items\":[]}".into());
    if let Err(e) = config::write_utf8(&path, &body) {
        log::write(&format!("Notifications write failed: {e}"));
    }
    pipe_client::send_notifications_changed();
}

fn snapshot(items: Vec<Value>) -> Value {
    let unread = items
        .iter()
        .filter(|i| !i.get("read").and_then(Value::as_bool).unwrap_or(false))
        .count();
    json!({
        "ok": true,
        "unread": unread,
        "items": items,
    })
}

fn new_item(kind: &str, key: &str, title: &str, body: &str, url: &str, link_label: Option<&str>) -> Value {
    let mut o = Map::new();
    o.insert("id".into(), Value::String(uuid::Uuid::new_v4().simple().to_string()));
    o.insert("kind".into(), Value::String(if kind.is_empty() { "info".into() } else { kind.into() }));
    o.insert("key".into(), Value::String(key.into()));
    o.insert("title".into(), Value::String(title.into()));
    o.insert("body".into(), Value::String(body.into()));
    o.insert("url".into(), Value::String(url.into()));
    o.insert("createdUtc".into(), Value::String(Utc::now().to_rfc3339()));
    o.insert("read".into(), Value::Bool(false));
    if let Some(ll) = link_label.filter(|s| !s.is_empty()) {
        o.insert("linkLabel".into(), Value::String(ll.into()));
    }
    Value::Object(o)
}

pub fn get() -> Value {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    snapshot(read_items())
}

// key identifies the thing being announced (an update version, say) so re-announcing it refreshes the existing row while deliberately leaving `read` alone -- re-checking for an update the user already dismissed must not light the badge up again
pub fn add(kind: &str, key: &str, title: &str, body: &str, url: &str, link_label: Option<&str>) -> Value {
    if title.trim().is_empty() {
        return json!({
            "ok": false,
            "message": locales::message("notifications.notificationNeedsATitle", &[]),
        });
    }
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let mut items = read_items();
    if !key.is_empty() {
        for item in &mut items {
            if item.get("key").and_then(Value::as_str) == Some(key)
                && let Some(o) = item.as_object_mut()
            {
                o.insert("title".into(), Value::String(title.into()));
                o.insert("body".into(), Value::String(body.into()));
                o.insert("url".into(), Value::String(url.into()));
                if let Some(ll) = link_label.filter(|s| !s.is_empty()) {
                    o.insert("linkLabel".into(), Value::String(ll.into()));
                }
                write_items(&items);
                return snapshot(items);
            }
        }
    }
    items.insert(0, new_item(kind, key, title, body, url, link_label));
    items.truncate(MAX_STORED);
    write_items(&items);
    snapshot(items)
}

pub fn announce(
    kind: &str,
    key: &str,
    title: &str,
    body: &str,
    popup: Option<Value>,
    url: &str,
    link_label: Option<&str>,
) -> bool {
    if title.trim().is_empty() {
        return false;
    }
    {
        let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
        let items = read_items();
        let mut keep: Vec<Value> = items
            .into_iter()
            .filter(|i| key.is_empty() || i.get("key").and_then(Value::as_str) != Some(key))
            .collect();
        keep.insert(0, new_item(kind, key, title, body, url, link_label));
        keep.truncate(MAX_STORED);
        write_items(&keep);
    }
    crate::done_popups::show(kind, title, popup)
}

pub fn forget(key: &str) {
    if key.is_empty() {
        return;
    }
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let items = read_items();
    let before = items.len();
    let keep: Vec<Value> = items
        .into_iter()
        .filter(|i| i.get("key").and_then(Value::as_str) != Some(key))
        .collect();
    if keep.len() != before {
        write_items(&keep);
    }
}

pub fn dismiss_key(key: &str) {
    forget(key);
}

pub fn mark_read(id: &str) -> Value {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let mut items = read_items();
    for item in &mut items {
        if item.get("id").and_then(Value::as_str) == Some(id)
            && let Some(o) = item.as_object_mut()
        {
            o.insert("read".into(), Value::Bool(true));
            write_items(&items);
            break;
        }
    }
    snapshot(items)
}

pub fn mark_unread(id: &str) -> Value {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let mut items = read_items();
    for item in &mut items {
        if item.get("id").and_then(Value::as_str) == Some(id)
            && let Some(o) = item.as_object_mut()
        {
            o.insert("read".into(), Value::Bool(false));
            write_items(&items);
            break;
        }
    }
    snapshot(items)
}

pub fn mark_all_read() -> Value {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let mut items = read_items();
    for item in &mut items {
        if let Some(o) = item.as_object_mut() {
            o.insert("read".into(), Value::Bool(true));
        }
    }
    write_items(&items);
    snapshot(items)
}

pub fn dismiss(id: &str) -> Value {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let items: Vec<Value> = read_items()
        .into_iter()
        .filter(|i| i.get("id").and_then(Value::as_str) != Some(id))
        .collect();
    write_items(&items);
    snapshot(items)
}

pub fn clear() -> Value {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let empty = Vec::new();
    write_items(&empty);
    snapshot(empty)
}

pub fn unread_count() -> usize {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    read_items()
        .iter()
        .filter(|i| !i.get("read").and_then(Value::as_bool).unwrap_or(false))
        .count()
}

pub fn announce_update(version: &str, notes: &str, release_url: &str) {
    if version.trim().is_empty() {
        return;
    }
    let title = locales::message("notifications.updateReplaykitVersion", &[("version", version.to_string())]);
    add("update", &format!("update:{version}"), &title, notes, release_url, None);
}
