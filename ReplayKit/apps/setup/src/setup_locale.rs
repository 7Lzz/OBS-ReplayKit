// the language of the setup windows: the language of obs (or the windows one) read from the message catalogs inside the exe, never from the network or the helper; any problem leaves the windows english
use crate::asset_bundle;
use crate::config;
use crate::error::SetupError;
use crate::obs;
use crate::setup_log;
use crate::win32;
use regex::Regex;
use replaykit_shared::language_match;
use replaykit_shared::message_catalog;
use replaykit_shared::obs_ini;
use replaykit_shared::values::{LANGUAGE_ENGLISH, REPLAYKIT_FOLDER_NAME};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::sync::{Mutex, OnceLock};
use zip::ZipArchive;

const MAX_LOCALE_BYTES: u64 = 4 * 1024 * 1024;
const I18N_RUNTIME_HTML: &str = include_str!("../../../ui/partials/_i18n.html");

fn locale_dir() -> String {
    format!("obs-studio/{REPLAYKIT_FOLDER_NAME}/locale/")
}

fn head_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<head(\s[^>]*)?>").unwrap())
}

// a text as the windows show it and as the setup log writes it, so the log a user sends stays english whatever language the installer ran in
#[derive(Clone, Debug, Default)]
pub struct Text {
    pub shown: String,
    pub english: String,
}

impl Text {
    pub fn new(shown: impl Into<String>, english: impl Into<String>) -> Self {
        Self {
            shown: shown.into(),
            english: english.into(),
        }
    }

    pub fn same(s: impl Into<String>) -> Self {
        let s = s.into();
        Self {
            shown: s.clone(),
            english: s,
        }
    }
}

struct LocaleState {
    loaded: bool,
    code: String,
    messages: Map<String, Value>,
    english: Map<String, Value>,
    english_of_shown: Option<HashMap<String, String>>,
}

fn state_lock() -> &'static Mutex<LocaleState> {
    static STATE: OnceLock<Mutex<LocaleState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(LocaleState {
            loaded: false,
            code: String::new(),
            messages: Map::new(),
            english: Map::new(),
            english_of_shown: None,
        })
    })
}

fn ensure() {
    let mut st = state_lock().lock().unwrap_or_else(|e| e.into_inner());
    if st.loaded {
        return;
    }
    st.loaded = true;
    st.code = LANGUAGE_ENGLISH.to_string();
    if let Err(e) = load_into(&mut st) {
        st.code = LANGUAGE_ENGLISH.to_string();
        setup_log::line(&format!("translations not loaded, using english: {e}"));
    }
}

pub fn message(id: &str, pairs: &[(&str, &str)]) -> String {
    ensure();
    let owned: Vec<(&str, String)> = pairs.iter().map(|&(k, v)| (k, v.to_string())).collect();
    let st = state_lock().lock().unwrap_or_else(|e| e.into_inner());
    message_catalog::text(st.messages.get(id), id, &st.code, &owned)
}

pub fn pair(id: &str, pairs: &[(&str, &str)]) -> Text {
    ensure();
    let owned: Vec<(&str, String)> = pairs.iter().map(|&(k, v)| (k, v.to_string())).collect();
    let st = state_lock().lock().unwrap_or_else(|e| e.into_inner());
    Text {
        shown: message_catalog::text(st.messages.get(id), id, &st.code, &owned),
        english: message_catalog::text(st.english.get(id), id, LANGUAGE_ENGLISH, &owned),
    }
}

// an error that says message id in the language of the installer and keeps its english for the log; the id comes first so the message checker finds the call
pub fn error(id: &str, pairs: &[(&str, &str)]) -> SetupError {
    let t = pair(id, pairs);
    SetupError::new(t.shown, t.english)
}

// the english of a whole message the windows showed, such as an error a step threw; text that is no single message comes back as it is
pub fn to_english(shown: &str) -> String {
    ensure();
    if shown.is_empty() {
        return shown.to_string();
    }
    let mut st = state_lock().lock().unwrap_or_else(|e| e.into_inner());
    if st.code == LANGUAGE_ENGLISH {
        return shown.to_string();
    }
    if st.english_of_shown.is_none() {
        let mut map = HashMap::new();
        for (k, v) in &st.messages {
            if let (Some(sv), Some(ev)) = (v.as_str(), st.english.get(k).and_then(Value::as_str)) {
                map.entry(sv.to_string()).or_insert_with(|| ev.to_string());
            }
        }
        st.english_of_shown = Some(map);
    }
    st.english_of_shown
        .as_ref()
        .and_then(|m| m.get(shown))
        .cloned()
        .unwrap_or_else(|| shown.to_string())
}

// puts the messages and the page runtime right after <head> so the first bound text the parser adds renders as it arrives
pub fn inject(html: &str) -> String {
    ensure();
    let Some(m) = head_open_re().find(html) else {
        return html.to_string();
    };
    let (code, msgs_json) = {
        let st = state_lock().lock().unwrap_or_else(|e| e.into_inner());
        let json = escape_html_json(&Value::Object(st.messages.clone()).to_string());
        (st.code.clone(), json)
    };
    let block = format!(
        "<script>window.RK_LANG={};window.RK_MESSAGES={};</script>{}",
        json_string(&code),
        msgs_json,
        I18N_RUNTIME_HTML
    );
    let mut out = String::with_capacity(html.len() + block.len());
    out.push_str(&html[..m.end()]);
    out.push_str(&block);
    out.push_str(&html[m.end()..]);
    out
}

fn load_into(st: &mut LocaleState) -> Result<(), String> {
    let Some(bytes) = asset_bundle::resource_bytes() else {
        return Ok(());
    };
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let message_path = format!("{}{}/", locale_dir(), message_catalog::FOLDER);
    read_messages(&mut zip, &message_path, LANGUAGE_ENGLISH, st)?;
    let chosen = match obs_language() {
        Some(c) => c,
        None => {
            let mut codes: Vec<String> = Vec::new();
            for i in 0..zip.len() {
                if let Ok(entry) = zip.by_index(i) {
                    let name = entry.name().replace('\\', "/");
                    if let Some(rest) = name.strip_prefix(&message_path)
                        && let Some(stem) = rest.strip_suffix(".json")
                        && language_match::is_supported(stem)
                    {
                        codes.push(stem.to_string());
                    }
                }
            }
            if !codes.iter().any(|c| c == LANGUAGE_ENGLISH) {
                codes.push(LANGUAGE_ENGLISH.to_string());
            }
            if let Some(exe) = obs::find_obs_exe()
                && let Some(dir) = exe.parent()
            {
                let ini = win32::full_path(&dir.join("..").join("..").join("data").join("obs-studio").join("locale.ini"));
                if ini.is_file()
                    && let Ok(list) = language_match::read_obs_languages(&ini)
                {
                    codes = list.into_iter().map(|(k, _)| k).collect();
                }
            }
            language_match::windows_default(&codes)
        }
    };
    if !language_match::is_supported(&chosen) || chosen == LANGUAGE_ENGLISH {
        return Ok(());
    }
    if read_messages(&mut zip, &message_path, &chosen, st)? {
        st.code = chosen;
    }
    Ok(())
}

fn read_messages(
    zip: &mut ZipArchive<Cursor<&'static [u8]>>,
    path: &str,
    language: &str,
    st: &mut LocaleState,
) -> Result<bool, String> {
    let entry_name = format!("{path}{language}.json");
    let found_idx = (0..zip.len()).find(|&i| {
        zip.by_index(i)
            .map(|e| e.name().replace('\\', "/").eq_ignore_ascii_case(&entry_name))
            .unwrap_or(false)
    });
    let Some(idx) = found_idx else {
        return Ok(false);
    };
    let Ok(mut entry) = zip.by_index(idx) else {
        return Ok(false);
    };
    if entry.size() > MAX_LOCALE_BYTES {
        return Ok(false);
    }
    let mut raw = String::new();
    entry.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let catalog = message_catalog::parse_catalog(&raw)?;
    if language == LANGUAGE_ENGLISH {
        st.english = catalog.clone();
        st.messages = catalog;
    } else {
        message_catalog::overlay(&mut st.messages, &catalog);
    }
    Ok(true)
}

// [General] Language of the obs user.ini, read only; None when it is missing or not a language code
fn obs_language() -> Option<String> {
    let path = config::obs_config().join("user.ini");
    if !path.is_file() {
        return None;
    }
    let text = fs::read_to_string(&path).ok()?;
    let value = obs_ini::get(&text, "General", "Language")?;
    let trimmed = value.trim();
    if language_match::is_code(trimmed) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn escape_html_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len() + 32);
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(c),
        }
    }
    out
}

// json string safe inside a script element: angle brackets, ampersands and the line separators are escaped so nothing can close the script
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}
