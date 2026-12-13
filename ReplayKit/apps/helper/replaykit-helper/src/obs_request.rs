// asks OBS through the plugin, which answers in the request and response shapes of obs-websocket v5: the request goes over the pipe and the answer comes back on /obs/reply, matched by a random ID so a page cannot answer in place of OBS
use crate::locales;
use crate::pipe_client;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Debug, Default)]
pub struct ObsResult {
    pub ok: bool,
    pub unavailable: bool,
    pub message: String,
    pub request_type: String,
    pub code: i32,
    pub data: Option<Value>,
}

impl ObsResult {
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("ok".into(), Value::Bool(self.ok));
        if self.unavailable {
            o.insert("unavailable".into(), Value::Bool(true));
        }
        if !self.request_type.is_empty() {
            o.insert("requestType".into(), Value::String(self.request_type.clone()));
        }
        if !self.ok {
            o.insert("message".into(), Value::String(self.message.clone()));
            if self.code != 0 {
                o.insert("code".into(), json!(self.code));
            }
        } else if let Some(ref d) = self.data {
            o.insert("data".into(), d.clone());
        }
        Value::Object(o)
    }
}

struct Waiting {
    body: Mutex<Option<String>>,
    cv: Condvar,
}

impl Waiting {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            body: Mutex::new(None),
            cv: Condvar::new(),
        })
    }
    fn set(&self, body: String) {
        let mut g = self.body.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(body);
        self.cv.notify_all();
    }
    fn wait_ms(&self, timeout_ms: u64) -> Option<String> {
        let guard = self.body.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref b) = *guard {
            return Some(b.clone());
        }
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, Duration::from_millis(timeout_ms), |v| v.is_none())
            .unwrap();
        guard.clone()
    }
}

struct ObsGlobals {
    closing: AtomicBool,
    pending: Mutex<HashMap<String, Arc<Waiting>>>,
}

fn og() -> &'static ObsGlobals {
    static OG: OnceLock<ObsGlobals> = OnceLock::new();
    OG.get_or_init(|| ObsGlobals {
        closing: AtomicBool::new(false),
        pending: Mutex::new(HashMap::new()),
    })
}

// set while OBS is asked to close for a restart or exit, when a request could only wait out its timeout
pub fn mark_obs_closing() {
    og().closing.store(true, Ordering::Relaxed);
}

// OBS stayed open after all
pub fn allow_requests() {
    og().closing.store(false, Ordering::Relaxed);
}

pub fn invoke(request_type: &str, request_data: Option<&Value>, timeout_ms: u64) -> ObsResult {
    // with the clip buffer on disk the replay buffer requests are answered by the plugin, which owns that buffer, and OBS never starts its own
    if let Some(routed) = crate::hooks::clip_buffer_try_invoke(request_type) {
        return routed;
    }
    if og().closing.load(Ordering::Relaxed) {
        return ObsResult {
            ok: false,
            unavailable: true,
            request_type: request_type.into(),
            message: locales::message("helper.obsIsClosing", &[]),
            code: 0,
            data: None,
        };
    }

    let id = uuid::Uuid::new_v4().simple().to_string();
    let waiting = Waiting::new();
    og().pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), waiting.clone());

    let json_str = match request_data {
        Some(v @ Value::Object(_)) => v.to_string(),
        _ => "{}".to_string(),
    };
    let body_opt = if pipe_client::send_obs_request(&id, request_type, &json_str) {
        waiting.wait_ms(timeout_ms.max(1000))
    } else {
        og().pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        return ObsResult {
            ok: false,
            unavailable: true,
            request_type: request_type.into(),
            message: locales::message("helper.thePluginIsNotConnected", &[]),
            code: 0,
            data: None,
        };
    };
    og().pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);

    let Some(body) = body_opt else {
        return ObsResult {
            ok: false,
            unavailable: true,
            request_type: request_type.into(),
            message: locales::message("helper.obsDidNotAnswer", &[]),
            code: 0,
            data: None,
        };
    };

    let Ok(reply @ Value::Object(_)) = serde_json::from_str::<Value>(&body) else {
        return ObsResult {
            ok: false,
            unavailable: true,
            request_type: request_type.into(),
            message: locales::message("helper.obsDidNotAnswer", &[]),
            code: 0,
            data: None,
        };
    };
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        return ObsResult {
            ok: true,
            unavailable: false,
            request_type: request_type.into(),
            message: String::new(),
            code: 100,
            data: reply.get("data").cloned(),
        };
    }
    let comment = reply
        .get("comment")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{request_type} failed."));
    ObsResult {
        ok: false,
        unavailable: reply.get("unavailable").and_then(Value::as_bool) == Some(true),
        request_type: request_type.into(),
        code: reply.get("code").and_then(Value::as_i64).unwrap_or(0) as i32,
        message: comment,
        data: None,
    }
}

pub fn answer(id: &str, body: &str) -> bool {
    let waiting = og().pending.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned();
    if let Some(w) = waiting {
        w.set(body.to_string());
        true
    } else {
        false
    }
}

pub fn save_replay_buffer() -> ObsResult {
    invoke("SaveReplayBuffer", None, 3000)
}
