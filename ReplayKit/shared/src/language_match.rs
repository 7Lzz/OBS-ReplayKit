// picks the language obs starts in when user.ini names none, the way obs picks it: the windows display languages in their order of preference, each matched to the languages on offer (the whole code first, else the first code with the same two letters), the first match winning; the helper and the installer both read it from here
use crate::values::{LANGUAGE_ENGLISH, SUPPORTED_LOCALES};
use regex::Regex;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::OnceLock;
use windows::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};

// what a language code of obs looks like; a code names a translation file, so nothing else is ever read as one
fn code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z]{2,3}-[A-Za-z]{2,4}$").expect("valid language code regex"))
}

pub fn is_code(code: &str) -> bool {
    code_re().is_match(code)
}

pub fn is_supported(code: &str) -> bool {
    SUPPORTED_LOCALES.contains(&code)
}

pub fn read_obs_languages(path: &Path) -> std::io::Result<Vec<(String, String)>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut current_code: Option<String> = None;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for line in reader.lines() {
        let raw = line?;
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
            current_code = Some(trimmed[1..trimmed.len() - 1].trim().to_string());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Name=")
            && let Some(ref code) = current_code
            && is_code(code)
            && seen.insert(code.clone())
        {
            out.push((code.clone(), rest.trim().to_string()));
        }
    }
    Ok(out)
}

pub fn preferred_ui_languages() -> Vec<String> {
    let mut count: u32 = 0;
    let mut len: u32 = 0;
    let ok = unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, None, &mut len) };
    if ok.is_err() || len == 0 {
        return vec![LANGUAGE_ENGLISH.to_string()];
    }
    let mut buf = vec![0u16; len as usize];
    let ok2 = unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            Some(windows::core::PWSTR(buf.as_mut_ptr())),
            &mut len,
        )
    };
    if ok2.is_err() {
        return vec![LANGUAGE_ENGLISH.to_string()];
    }
    let mut langs = Vec::new();
    let mut start = 0;
    for i in 0..buf.len() {
        if buf[i] == 0 {
            if i > start {
                langs.push(String::from_utf16_lossy(&buf[start..i]));
            }
            start = i + 1;
        }
    }
    if langs.is_empty() {
        langs.push(LANGUAGE_ENGLISH.to_string());
    }
    langs
}

pub fn windows_default(available: &[String]) -> String {
    for windows in preferred_ui_languages() {
        let mut lang_match: Option<&String> = None;
        for code in available {
            if windows
                .get(..code.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(code))
            {
                return code.clone();
            }
            if lang_match.is_none()
                && let (Some(win_lang), Some(code_lang)) = (windows.get(..2), code.get(..2))
                && win_lang.eq_ignore_ascii_case(code_lang)
            {
                lang_match = Some(code);
            }
        }
        if let Some(m) = lang_match {
            return m.clone();
        }
    }
    LANGUAGE_ENGLISH.to_string()
}
