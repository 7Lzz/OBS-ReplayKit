// transient popup cards shown when a background job finishes; callers can leave a persistent notice when the plugin cannot show a card
use crate::pipe_client;
use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

const MAX_KEPT: usize = 20;

#[derive(Default)]
struct Store {
    items: HashMap<String, Value>,
    order: VecDeque<String>,
}

fn store() -> &'static Mutex<Store> {
    static S: OnceLock<Mutex<Store>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Store::default()))
}

// popup: icon ("check", "gif", "warning"), media (a helper path), text, big, detail, action { label, kind, file | url }. returns false when the plugin could not be asked (pipe closed), so a caller can leave the result somewhere else
pub fn show(kind: &str, title: &str, popup: Option<Value>) -> bool {
    if title.trim().is_empty() {
        return false;
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let mut map = match popup {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    map.insert("id".into(), Value::String(id.clone()));
    map.insert(
        "kind".into(),
        Value::String(if kind.is_empty() { "done".into() } else { kind.into() }),
    );
    map.insert("title".into(), Value::String(title.into()));
    {
        let mut s = store().lock().unwrap_or_else(|e| e.into_inner());
        s.items.insert(id.clone(), Value::Object(map));
        s.order.push_back(id.clone());
        while s.order.len() > MAX_KEPT {
            if let Some(old) = s.order.pop_front() {
                s.items.remove(&old);
            }
        }
    }
    pipe_client::send_done_popup(&id)
}

pub fn get(id: &str) -> Option<Value> {
    if id.is_empty() {
        return None;
    }
    store().lock().unwrap_or_else(|e| e.into_inner()).items.get(id).cloned()
}
