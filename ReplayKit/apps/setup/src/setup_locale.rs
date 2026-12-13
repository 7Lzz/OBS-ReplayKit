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
use std::sync::{Mutex, OnceLock};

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
    let Some(res) = asset_bundle::with_bundle_index(|idx| load_into_from_index(st, idx)) else {
        return Ok(());
    };
    res
}

fn load_into_from_index(
    st: &mut LocaleState,
    idx: &mut asset_bundle::ZipIndex<'_>,
) -> Result<(), String> {
    let message_path = format!("{}{}/", locale_dir(), message_catalog::FOLDER);
    read_messages_from_index(idx, &message_path, LANGUAGE_ENGLISH, st)?;
    let chosen = match obs_language() {
        Some(c) => c,
        None => {
            let mut codes: Vec<String> = Vec::new();
            for name in idx.names() {
                if let Some(rest) = name.strip_prefix(&message_path)
                    && let Some(stem) = rest.strip_suffix(".json")
                    && language_match::is_supported(stem)
                {
                    codes.push(stem.to_string());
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
    if read_messages_from_index(idx, &message_path, &chosen, st)? {
        st.code = chosen;
    }
    Ok(())
}

fn read_messages_from_index(
    idx: &mut asset_bundle::ZipIndex<'_>,
    path: &str,
    language: &str,
    st: &mut LocaleState,
) -> Result<bool, String> {
    let entry_name = format!("{path}{language}.json");
    let Some(raw) = idx.read_entry_string(&entry_name, MAX_LOCALE_BYTES)? else {
        return Ok(false);
    };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin_page;
    use std::io::{Cursor, Read as _, Write as _};
    use std::time::Instant;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipArchive, ZipWriter};

    #[test]
    fn indexed_zip_lookup_benchmark_vs_linear_rescan() {
        // build a multi-entry zip fixture resembling assets.bundle.zip (~250 compressed entries)
        let mut raw = Cursor::new(Vec::new());
        {
            let mut w = ZipWriter::new(&mut raw);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for i in 0..240 {
                w.start_file(
                    format!("obs-studio/obs-replayKit/icons/nav/item_{i:03}.svg"),
                    opts,
                )
                .unwrap();
                w.write_all(b"<svg viewBox=\"0 0 24 24\"><path d=\"M0 0h24v24H0z\"/></svg>")
                    .unwrap();
            }
            w.start_file(
                "obs-studio/obs-replayKit/obs-custom-dock/update-art.webp",
                opts,
            )
            .unwrap();
            w.write_all(&[0x52u8; 4096]).unwrap();
            w.start_file("obs-studio/obs-replayKit/icons/replaykit.ico", opts)
                .unwrap();
            w.write_all(&[0x00u8, 0x00, 0x01, 0x00, 0x01, 0x00]).unwrap();
            w.start_file("obs-studio/obs-replayKit/icons/action/check.svg", opts)
                .unwrap();
            w.write_all(b"<svg/>").unwrap();
            w.start_file("obs-studio/obs-replayKit/locale/messages/en-US.json", opts)
                .unwrap();
            w.write_all(br#"{"en-US":{"setup.windowTitle":"OBS ReplayKit Setup"}}"#)
                .unwrap();
            w.start_file("obs-studio/obs-replayKit/locale/messages/de-DE.json", opts)
                .unwrap();
            w.write_all(br#"{"de-DE":{"setup.windowTitle":"OBS ReplayKit Einrichtung"}}"#)
                .unwrap();
            w.finish().unwrap();
        }
        let bytes = raw.into_inner();

        let targets = [
            "obs-studio/obs-replayKit/locale/messages/en-US.json",
            "obs-studio/obs-replayKit/locale/messages/de-DE.json",
            "obs-studio/obs-replayKit/obs-custom-dock/update-art.webp",
            "obs-studio/obs-replayKit/icons/replaykit.ico",
            "obs-studio/obs-replayKit/icons/action/check.svg",
        ];

        // legacy unindexed approach: open ZipArchive per lookup + linear by_index scan
        let mut legacy_parses = 0usize;
        let mut legacy_scans = 0usize;
        let t_before = Instant::now();
        for _ in 0..20 {
            for target in targets {
                legacy_parses += 1;
                let mut zip = ZipArchive::new(Cursor::new(bytes.as_slice())).unwrap();
                let idx = (0..zip.len()).find(|&i| {
                    legacy_scans += 1;
                    zip.by_index(i)
                        .map(|e| e.name().replace('\\', "/").eq_ignore_ascii_case(target))
                        .unwrap_or(false)
                });
                let mut buf = Vec::new();
                zip.by_index(idx.unwrap()).unwrap().read_to_end(&mut buf).unwrap();
                assert!(!buf.is_empty());
            }
        }
        let before_ms = t_before.elapsed().as_secs_f64() * 1000.0;

        // indexed approach: single ZipArchive parse + O(1) HashMap lookups
        let t_after = Instant::now();
        let mut idx = asset_bundle::ZipIndex::open(&bytes).unwrap();
        let after_parses = 1usize;
        for _ in 0..20 {
            let mut st = LocaleState {
                loaded: true,
                code: LANGUAGE_ENGLISH.to_string(),
                messages: Map::new(),
                english: Map::new(),
                english_of_shown: None,
            };
            load_into_from_index(&mut st, &mut idx).unwrap();
            assert!(!st.english.is_empty());
            assert!(!builtin_page::bundled_data_uri_from(&mut idx, targets[2], "image/webp").is_empty());
            assert!(!builtin_page::bundled_data_uri_from(&mut idx, targets[3], "image/x-icon").is_empty());
            assert!(!builtin_page::bundled_data_uri_from(&mut idx, targets[4], "image/svg+xml").is_empty());
        }
        let after_ms = t_after.elapsed().as_secs_f64() * 1000.0;

        println!(
            "[M3 bench zip index 20x boot lookups] before: {before_ms:.2} ms ({legacy_parses} parses, {legacy_scans} entry scans) -> after: {after_ms:.2} ms ({after_parses} parse, 0 linear scans)"
        );
        assert!(after_ms < before_ms);
    }
}
