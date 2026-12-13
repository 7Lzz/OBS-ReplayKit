// local command channel enabled while developmentMode and sdkMode are both on; answers helper commands directly and forwards plugin.* commands over the IPC pipe to the native plugin
use crate::config;
use crate::locales;
use crate::pipe_client;
use crate::state::{constants, state};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

const MAX_TAIL_LINES: usize = 500;
// the tail of a log is read from the end of the file, so a log that has grown large is not read whole
const TAIL_WINDOW_BYTES: u64 = 256 * 1024;
const PLUGIN_PREFIX: &str = "plugin.";

type CommandFn = Box<dyn Fn(&Map<String, Value>) -> Value + Send + Sync>;

struct Command {
    description: String,
    run: CommandFn,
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
        *self.body.lock().unwrap_or_else(|e| e.into_inner()) = Some(body);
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

struct SdkGlobals {
    commands: Mutex<BTreeMap<String, Command>>,
    pending: Mutex<HashMap<i32, Arc<Waiting>>>,
    last_id: AtomicI32,
}

fn sg() -> &'static SdkGlobals {
    static SG: OnceLock<SdkGlobals> = OnceLock::new();
    SG.get_or_init(|| {
        let g = SdkGlobals {
            commands: Mutex::new(BTreeMap::new()),
            pending: Mutex::new(HashMap::new()),
            last_id: AtomicI32::new(0),
        };
        register_defaults(&g);
        g
    })
}

fn name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,63}$").unwrap())
}

fn insert_cmd(g: &SdkGlobals, name: &str, desc: &str, f: impl Fn(&Map<String, Value>) -> Value + Send + Sync + 'static) {
    g.commands.lock().unwrap_or_else(|e| e.into_inner()).insert(
        name.to_string(),
        Command {
            description: desc.to_string(),
            run: Box::new(f),
        },
    );
}

fn register_defaults(g: &SdkGlobals) {
    insert_cmd(g, "update.badge", "shows the update button of the title bar for args.version (9.9.9 when left out) as if the update check had found it, or takes it away with args.clear; the next update check, every 30 minutes, puts the real state back", |args| {
        let clear = args.get("clear").and_then(Value::as_bool) == Some(true);
        let ver = if clear { "" } else { args.get("version").and_then(Value::as_str).unwrap_or("9.9.9") };
        crate::hooks::sdk_update_badge(ver)
    });
    insert_cmd(g, "update.obs-badge", "shows the grey obs update button of the title bar for args.version (99.0.0 when left out) as if the obs check had found it, or takes it away with args.clear; the next obs check puts the real state back", |args| {
        let clear = args.get("clear").and_then(Value::as_bool) == Some(true);
        let ver = if clear { "" } else { args.get("version").and_then(Value::as_str).unwrap_or("99.0.0") };
        crate::hooks::sdk_obs_update_badge(ver)
    });
    insert_cmd(g, "helper.info", "version, process id, uptime, the switches that matter and the ffmpeg of the helper", helper_info);
    insert_cmd(g, "power.wake", "whether the playback display wake lock is currently held, its holder pid and active playback leases", |_| crate::playback_wake::status());
    insert_cmd(g, "share.window.state", "the share window: live or card, frames received and presented, presents per second, its texture, gpu, hold and keep times and the audio it plays", |_| crate::hooks::sdk_share_window_state());
    insert_cmd(g, "share.window.card", "shows the card of the share window for args.seconds (1 to 60), while share preview is on", |args| {
        let seconds = args.get("seconds").and_then(Value::as_i64).unwrap_or(10);
        if !(1..=60).contains(&seconds) {
            return json!({ "ok": false, "message": "seconds must be 1 to 60" });
        }
        crate::hooks::sdk_share_window_card(seconds as i32)
    });
    insert_cmd(g, "capture.state", "reports accepted native capture evidence without exposing process paths", |_| crate::hooks::sdk_capture_state());
    insert_cmd(g, "discord.stream", "whether a discord client streams something other than the share window with its sound, which holds the share audio so viewers do not hear it twice, and what each discord log says", |_| crate::hooks::sdk_discord_stream_state());
    insert_cmd(g, "presence.state", "the discord rich presence: whether it is on and set up, the game it follows, whether discord is connected, the activity it shows and the last error", |_| crate::hooks::sdk_presence_state());
    insert_cmd(g, "roblox.state", "the roblox experience the roblox logs say is open now, and how many experiences have a name and icon", |_| crate::hooks::sdk_roblox_state());
    insert_cmd(g, "settings.get", "the settings, or only the keys named in args.keys", settings_get);
    insert_cmd(g, "settings.set", "saves the settings in args.values the way the settings page does", settings_set);
    insert_cmd(g, "log.tail", "the last args.lines lines of a helper log; args.name is helper, upload or compress", log_tail);
    insert_cmd(g, "obs.log.tail", "the last args.lines lines of the newest obs log; args.filter keeps only the lines that contain it", obs_log_tail);
    insert_cmd(g, "clip.audio", "the tracks of the clip args.name as its mp4 holds them: kind, enabled flag and alternate group", |args| {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        crate::hooks::sdk_clip_audio(name)
    });
    insert_cmd(g, "account.picture", "hides the profile picture from the title bar and the account menu while args.hidden is true, without touching the file; a restart of the helper shows it again", |args| {
        let hidden = args.get("hidden").and_then(Value::as_bool) == Some(true);
        crate::hooks::sdk_account_picture_hidden(hidden)
    });
}

pub fn enabled() -> bool {
    let raw = config::read_settings_raw();
    raw.get("developmentMode").and_then(Value::as_bool) == Some(true)
        && raw.get("sdkMode").and_then(Value::as_bool) == Some(true)
}

pub fn register(name: &str, desc: &str, f: impl Fn(&Map<String, Value>) -> Value + Send + Sync + 'static) {
    insert_cmd(sg(), name, desc, f);
}

fn fail(msg: &str) -> Value {
    json!({ "ok": false, "message": msg })
}

pub fn list() -> Value {
    let mut cmds = Vec::new();
    for (name, cmd) in sg().commands.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        cmds.push(json!({
            "name": name,
            "description": cmd.description,
            "runsIn": "helper",
        }));
    }
    cmds.push(json!({
        "name": format!("{PLUGIN_PREFIX}commands"),
        "description": "the commands of the native plugin, all named plugin.<name>",
        "runsIn": "plugin",
    }));
    json!({ "ok": true, "commands": cmds })
}

pub fn execute(name: &str, args: Option<&Map<String, Value>>) -> Value {
    if !name_re().is_match(name) {
        return fail(&locales::message("helper.badCommandName", &[]));
    }
    let empty = Map::new();
    let args_ref = args.unwrap_or(&empty);
    {
        let map = sg().commands.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cmd) = map.get(name) {
            return (cmd.run)(args_ref);
        }
    }
    if let Some(sub) = name.strip_prefix(PLUGIN_PREFIX) {
        return run_in_plugin(sub, args_ref);
    }
    fail(&format!("Unknown command: {name}"))
}

// ascii only, so nothing in the line can be read by the pipe as the end of it
fn escape_non_ascii_json(v: &Value) -> String {
    let raw = v.to_string();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if (ch as u32) < 0x80 {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

fn run_in_plugin(name: &str, args: &Map<String, Value>) -> Value {
    let id = sg().last_id.fetch_add(1, Ordering::SeqCst) + 1;
    let waiting = Waiting::new();
    sg().pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, waiting.clone());
    let json_str = escape_non_ascii_json(&Value::Object(args.clone()));
    if json_str.len() + name.len() + 32 > pipe_client::MAX_LINE_BYTES {
        sg().pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        return fail("args are too large to pass to the plugin.");
    }
    if !pipe_client::send_sdk(id, name, &json_str) {
        sg().pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        return fail(&locales::message("helper.thePluginIsNotConnected", &[]));
    }
    let body = waiting.wait_ms(8000);
    sg().pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    let Some(body) = body else {
        return fail(&locales::message("helper.thePluginDidNotAnswerIn", &[]));
    };
    match serde_json::from_str::<Value>(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => fail(&locales::message("helper.thePluginAnsweredWithSomethingThat", &[])),
    }
}

// the plugin calling back over HTTP with the answer to a command it was sent; false when nothing is waiting for that ID any more
pub fn answer(id: i32, body: &str) -> bool {
    let waiting = sg().pending.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned();
    if let Some(w) = waiting {
        w.set(body.to_string());
        true
    } else {
        false
    }
}

fn helper_info(_: &Map<String, Value>) -> Value {
    let settings = config::read_settings_raw();
    json!({
        "ok": true,
        "version": crate::hooks::installed_version(),
        "pid": std::process::id(),
        "uptimeSeconds": state().started_at.elapsed().as_secs() as i64,
        "pluginConnected": state().ipc_connected.load(Ordering::Relaxed),
        "developmentMode": settings.get("developmentMode").and_then(Value::as_bool).unwrap_or(false),
        "sdkMode": settings.get("sdkMode").and_then(Value::as_bool).unwrap_or(false),
        "logEnabled": state().log_enabled.load(Ordering::Relaxed),
        "logDir": constants::log_dir().to_string_lossy().to_string(),
        "ffmpeg": crate::hooks::ffmpeg_path(),
    })
}

fn settings_get(args: &Map<String, Value>) -> Value {
    let settings = config::read_settings_raw();
    let Some(keys) = args.get("keys").and_then(Value::as_array) else {
        return json!({ "ok": true, "settings": settings });
    };
    if keys.is_empty() {
        return json!({ "ok": true, "settings": settings });
    }
    let mut picked = Map::new();
    for key in keys {
        if let Some(name) = key.as_str()
            && let Some(val) = settings.get(name)
        {
            picked.insert(name.to_string(), val.clone());
        }
    }
    json!({ "ok": true, "settings": picked })
}

fn settings_set(args: &Map<String, Value>) -> Value {
    let Some(values) = args.get("values").and_then(Value::as_object) else {
        return fail("args.values is required.");
    };
    if values.is_empty() {
        return fail("args.values is required.");
    }
    let body = Value::Object(values.clone()).to_string();
    crate::hooks::sdk_settings_set(&body)
}

fn lines_of(args: &Map<String, Value>, fallback: usize) -> usize {
    let n = args
        .get("lines")
        .and_then(Value::as_i64)
        .unwrap_or(fallback as i64);
    n.clamp(1, MAX_TAIL_LINES as i64) as usize
}

fn tail_file(path: &Path, lines: usize, filter: Option<&str>) -> Value {
    if !path.is_file() {
        return json!({ "ok": true, "path": path.to_string_lossy().to_string(), "lines": [] });
    }
    let Ok(mut f) = File::open(path) else {
        return json!({ "ok": true, "path": path.to_string_lossy().to_string(), "lines": [] });
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let from = len.saturating_sub(TAIL_WINDOW_BYTES);
    let _ = f.seek(SeekFrom::Start(from));
    let mut bytes = Vec::new();
    let _ = f.read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes);
    let filter_lower = filter.filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
    let filtered: Vec<&str> = text
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .filter(|l| match &filter_lower {
            Some(fl) => l.to_ascii_lowercase().contains(fl),
            None => true,
        })
        .collect();
    let start = filtered.len().saturating_sub(lines);
    let picked: Vec<Value> = filtered[start..].iter().map(|s| Value::String((*s).into())).collect();
    json!({
        "ok": true,
        "path": path.to_string_lossy().to_string(),
        "lines": picked,
    })
}

fn log_tail(args: &Map<String, Value>) -> Value {
    let name = args.get("name").and_then(Value::as_str).unwrap_or("helper");
    let path = match name {
        "upload" => constants::upload_log_path(),
        "compress" => constants::compress_log_path(),
        "helper" => constants::helper_log_path(),
        _ => return fail("args.name is helper, upload or compress."),
    };
    tail_file(&path, lines_of(args, 50), None)
}

fn obs_log_tail(args: &Map<String, Value>) -> Value {
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let dir = PathBuf::from(appdata).join("obs-studio").join("logs");
    if !dir.is_dir() {
        return fail(&locales::message("helper.theObsLogFolderWasNot", &[]));
    }
    let newest = std::fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("txt")))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    let Some(newest) = newest else {
        return fail(&locales::message("helper.thereIsNoObsLogYet", &[]));
    };
    tail_file(&newest, lines_of(args, 80), args.get("filter").and_then(Value::as_str))
}
