// the language of OBS and ReplayKit, one setting: OBS keeps it in user.ini [General] Language and with none set takes the first Windows display language it ships, the same rule this module follows; ReplayKit takes its text from the message catalogs in obs-replayKit\locale\messages\<code>.json, and a message a catalog lacks stays English
use crate::shared::{language_match, message_catalog, obs_ini};
use crate::shared_values::LANGUAGE_ENGLISH;
use crate::state::constants;
use crate::win32;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Globalization::{GetLocaleInfoEx, LOCALE_SENGLISHDISPLAYNAME};
use windows::core::PCWSTR;

pub const ENGLISH: &str = LANGUAGE_ENGLISH;
pub const FOLLOW_WINDOWS: &str = "-";

#[derive(Clone, Debug)]
pub struct Language {
    pub code: String,
    pub name: String,
    pub english_name: String,
}

#[derive(Default)]
struct LocaleCache {
    list_stamp: String,
    list: Option<Vec<Language>>,
    obs_codes: Vec<String>,
    // locale selection applies on restart, so message assets are cached for this helper session
    messages_by_code: HashMap<String, Map<String, Value>>,
    message_versions: HashMap<String, String>,
    inline_messages: HashMap<String, String>,
    locale_ini: Option<PathBuf>,
    language_unconfirmed: bool,
}

fn cache() -> &'static Mutex<LocaleCache> {
    static CACHE: OnceLock<Mutex<LocaleCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LocaleCache::default()))
}

pub fn english_name_of(code: &str) -> String {
    if !code.is_empty() {
        let wide = win32::to_wide(code);
        let mut buf = vec![0u16; 256];
        let len = unsafe {
            GetLocaleInfoEx(
                PCWSTR(wide.as_ptr()),
                LOCALE_SENGLISHDISPLAYNAME,
                Some(&mut buf),
            )
        };
        if len > 1 {
            let name = win32::from_wide_null(&buf[..(len as usize - 1)]);
            if !name.is_empty() && !name.to_ascii_lowercase().starts_with("unknown") {
                return name;
            }
        }
    }
    match code {
        "en-US" => "English (United States)",
        "de-DE" => "German (Germany)",
        "es-ES" => "Spanish (Spain)",
        "fr-FR" => "French (France)",
        "ja-JP" => "Japanese (Japan)",
        "pt-BR" => "Portuguese (Brazil)",
        "ru-RU" => "Russian (Russia)",
        "zh-CN" => "Chinese (Simplified, China)",
        _ => "",
    }
    .to_string()
}

pub fn escape_html_json(raw_json: &str) -> String {
    raw_json
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\'', "\\u0027")
}

fn load_messages_locked(c: &mut LocaleCache, req_code: &str) -> Map<String, Value> {
    let code = if language_match::is_supported(req_code) {
        req_code
    } else {
        ENGLISH
    };
    if let Some(m) = c.messages_by_code.get(code) {
        return m.clone();
    }
    let mut messages = if code == ENGLISH {
        Map::new()
    } else {
        load_messages_locked(c, ENGLISH)
    };
    let path = constants::app_locale_dir()
        .join(message_catalog::FOLDER)
        .join(format!("{code}.json"));
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() <= 4 * 1024 * 1024
        && let Ok(text) = fs::read_to_string(&path)
    {
        match message_catalog::parse_catalog(&text) {
            Ok(cat) => {
                if code == ENGLISH {
                    messages = cat;
                } else {
                    message_catalog::overlay(&mut messages, &cat);
                }
            }
            Err(e) => crate::log::write(&format!("Could not load message catalog {code}: {e}")),
        }
    }
    let serialized = serde_json::to_string(&Value::Object(messages.clone())).unwrap_or_default();
    let digest = Sha256::digest(serialized.as_bytes());
    let ver: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    c.message_versions.insert(code.to_string(), ver);
    c.messages_by_code.insert(code.to_string(), messages.clone());
    messages
}

pub fn messages(code: &str) -> Map<String, Value> {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    load_messages_locked(&mut c, code)
}

pub fn bundle_version(code: &str) -> String {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    let key = if language_match::is_supported(code) { code } else { ENGLISH };
    load_messages_locked(&mut c, key);
    c.message_versions.get(key).cloned().unwrap_or_default()
}

pub fn inline_catalog(code: &str) -> String {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    let key = if language_match::is_supported(code) { code } else { ENGLISH };
    if let Some(s) = c.inline_messages.get(key) {
        return s.clone();
    }
    let m = load_messages_locked(&mut c, key);
    let raw = serde_json::to_string(&Value::Object(m)).unwrap_or_else(|_| "{}".into());
    let escaped = escape_html_json(&raw);
    c.inline_messages.insert(key.to_string(), escaped.clone());
    escaped
}

pub fn message(id: &str, pairs: &[(&str, String)]) -> String {
    let code = current();
    let m = messages(&code);
    message_catalog::text(m.get(id), id, &code, pairs)
}

fn obs_install_root() -> PathBuf {
    if let Some(obs_exe) = constants::resolve_obs_exe()
        && let Some(root) = obs_exe.parent().and_then(|p| p.parent()).and_then(|p| p.parent())
    {
        return root.to_path_buf();
    }
    PathBuf::from(r"C:\Program Files\obs-studio")
}

// finding the OBS install opens the running OBS and queries its path, and every message asks for the language list, so the path of locale.ini is found once and looked for again only once that file is gone
fn locale_ini_path(c: &mut LocaleCache) -> PathBuf {
    if let Some(ref p) = c.locale_ini
        && p.is_file()
    {
        return p.clone();
    }
    let p = obs_install_root().join("data").join("obs-studio").join("locale.ini");
    c.locale_ini = Some(p.clone());
    p
}

// the supported languages of ReplayKit with the names from the installed OBS locale list
pub fn available() -> Vec<Language> {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    let ini = locale_ini_path(&mut c);
    let mut stamp = fs::metadata(&ini)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().to_string())
        .unwrap_or_else(|| "none".into());
    if c.list.is_some() && !c.list_stamp.is_empty() && c.list_stamp == stamp {
        return c.list.clone().unwrap();
    }
    let mut list = Vec::new();
    let mut obs_codes = Vec::new();
    if stamp != "none" {
        match language_match::read_obs_languages(&ini) {
            Ok(items) => {
                for (code, name) in items {
                    obs_codes.push(code.clone());
                    if language_match::is_supported(&code) {
                        list.push(Language {
                            english_name: english_name_of(&code),
                            code,
                            name,
                        });
                    }
                }
            }
            Err(e) => {
                crate::log::write(&format!("Locales.Available: {e}"));
                list.clear();
                obs_codes.clear();
                stamp.clear();
            }
        }
    }
    if !list.iter().any(|l| l.code == ENGLISH) {
        list.insert(
            0,
            Language {
                code: ENGLISH.into(),
                name: "English".into(),
                english_name: "English".into(),
            },
        );
    }
    if !obs_codes.iter().any(|x| x == ENGLISH) {
        obs_codes.insert(0, ENGLISH.into());
    }
    c.obs_codes = obs_codes;
    c.list = Some(list.clone());
    c.list_stamp = stamp;
    list
}

pub fn is_available(code: &str) -> bool {
    available().iter().any(|l| l.code == code)
}

// the language OBS starts in next: the user.ini key, or the Windows language when there is none
pub fn picked() -> String {
    let user_ini = constants::obs_config_dir().join("user.ini");
    if let Ok(text) = fs::read_to_string(&user_ini)
        && let Some(saved) = obs_ini::get(&text, "General", "Language")
        && language_match::is_code(&saved)
    {
        return saved;
    }
    FOLLOW_WINDOWS.into()
}

// the Windows default, matched against the languages OBS ships by the same rule OBS uses
fn windows_default() -> String {
    let _ = available();
    let codes = cache().lock().unwrap_or_else(|e| e.into_inner()).obs_codes.clone();
    language_match::windows_default(&codes)
}

pub fn effective(choice: &str) -> String {
    if choice == FOLLOW_WINDOWS {
        windows_default()
    } else {
        choice.to_string()
    }
}

// the language OBS runs in when ReplayKit supports it, otherwise English; a pick only takes over once OBS restarts, so the pages keep the language of the native chrome until then
pub fn current() -> String {
    let running = crate::pipe_client::obs_locale().unwrap_or_else(|| effective(&picked()));
    if is_available(&running) {
        running
    } else {
        ENGLISH.into()
    }
}

pub fn can_select(choice: &str) -> bool {
    choice == FOLLOW_WINDOWS || is_available(choice) || (language_match::is_code(choice) && choice == picked())
}

pub fn to_json() -> Value {
    let mut options: Vec<Value> = available()
        .into_iter()
        .map(|l| {
            json!({
                "code": l.code,
                "name": l.name,
                "englishName": l.english_name,
                "preview": l.code,
            })
        })
        .collect();
    let win = windows_default();
    let win_preview = if is_available(&win) { win } else { ENGLISH.into() };
    options.insert(
        0,
        json!({
            "code": FOLLOW_WINDOWS,
            "name": crate::locales::message("settings.followWindowsLanguage", &[]),
            "preview": win_preview,
        }),
    );
    let saved = picked();
    if saved != FOLLOW_WINDOWS && !is_available(&saved) {
        let en = english_name_of(&saved);
        options.push(json!({
            "code": saved,
            "name": if en.is_empty() { saved.as_str() } else { en.as_str() },
            "preview": ENGLISH,
        }));
    }
    Value::Array(options)
}

pub fn apply_to_obs(choice: &str) -> (bool, bool) {
    if !can_select(choice) {
        return (false, false);
    }
    let user_ini = constants::obs_config_dir().join("user.ini");
    let saved = fs::read_to_string(&user_ini)
        .ok()
        .and_then(|t| obs_ini::get(&t, "General", "Language"))
        .unwrap_or_default();
    let desired = if choice == FOLLOW_WINDOWS { "" } else { choice };
    let unconfirmed = cache().lock().unwrap_or_else(|e| e.into_inner()).language_unconfirmed;
    if unconfirmed || saved != desired {
        let ok = crate::pipe_client::apply_obs_config("LANGUAGE", choice, 3000);
        cache().lock().unwrap_or_else(|e| e.into_inner()).language_unconfirmed = !ok;
        if !ok {
            return (false, false);
        }
    }
    let running = crate::pipe_client::obs_locale();
    let restart = running
        .as_deref()
        .is_some_and(|r| !effective(choice).eq_ignore_ascii_case(r));
    (true, restart)
}
