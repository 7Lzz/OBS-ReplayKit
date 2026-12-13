// localized message overlay, CLDR cardinal plural selection, and placeholder formatting
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

pub const FOLDER: &str = "messages";

fn placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{([A-Za-z0-9_]+)\}").expect("valid placeholder regex"))
}

pub fn parse_catalog(raw: &str) -> Result<Map<String, Value>, String> {
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    match serde_json::from_str::<Value>(clean) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err("message catalog is not a JSON object".into()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn overlay(english: &mut Map<String, Value>, translations: &Map<String, Value>) {
    for (key, value) in english.iter_mut() {
        let Some(translated) = translations.get(key) else {
            continue;
        };
        if value.is_string() {
            if let Some(s) = translated.as_str()
                && !s.trim().is_empty()
            {
                *value = Value::String(s.to_string());
            }
        } else if value.is_object()
            && let Some(plural) = translated.as_object()
            && plural.get("other").and_then(Value::as_str).is_some()
        {
            *value = Value::Object(plural.clone());
        }
    }
}

// the cldr cardinal rules of the supported languages for whole numbers, the categories xtask i18n asks each translation for
pub fn plural_form(locale: &str, n: i64) -> &'static str {
    let n = n.unsigned_abs();
    let lang = locale.get(..2).unwrap_or("");
    match lang {
        "ja" | "zh" => "other",
        "ru" => {
            if n % 10 == 1 && n % 100 != 11 {
                "one"
            } else if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) {
                "few"
            } else {
                "many"
            }
        }
        "fr" | "pt" => {
            if n <= 1 {
                "one"
            } else if n.is_multiple_of(1_000_000) {
                "many"
            } else {
                "other"
            }
        }
        "es" => {
            if n == 1 {
                "one"
            } else if n != 0 && n.is_multiple_of(1_000_000) {
                "many"
            } else {
                "other"
            }
        }
        _ => {
            if n == 1 {
                "one"
            } else {
                "other"
            }
        }
    }
}

fn format_grouped_int(n: i64, locale: &str) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let sep = match locale.get(..2).unwrap_or("") {
        "de" | "es" | "pt" => ".",
        "fr" | "ru" => "\u{00A0}",
        _ => ",",
    };
    let mut out = String::new();
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            for s in sep.chars().rev() {
                out.push(s);
            }
        }
        out.push(ch);
    }
    if neg {
        out.push('-');
    }
    out.chars().rev().collect()
}

// a plural message takes the form its whole-number count needs in the language, the way Intl.PluralRules picks it on the pages, and the count is written the way the language writes numbers
pub fn text(message: Option<&Value>, id: &str, locale: &str, pairs: &[(&str, String)]) -> String {
    let Some(msg) = message else {
        return format_str(id, pairs);
    };
    if let Some(forms) = msg.as_object() {
        let mut owned: Vec<(&str, String)> = pairs.to_vec();
        let mut form: Option<&str> = None;
        for (k, v) in &mut owned {
            if *k == "count"
                && let Ok(count) = v.parse::<i64>()
            {
                form = forms.get(plural_form(locale, count)).and_then(Value::as_str);
                *v = format_grouped_int(count, locale);
            }
        }
        let template = form
            .or_else(|| forms.get("other").and_then(Value::as_str))
            .unwrap_or(id);
        return format_str(template, &owned);
    }
    let template = msg.as_str().unwrap_or(id);
    format_str(template, pairs)
}

pub fn format_str(template: &str, pairs: &[(&str, String)]) -> String {
    if pairs.is_empty() {
        return template.to_string();
    }
    let map: HashMap<&str, &str> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    placeholder_re()
        .replace_all(template, |caps: &regex::Captures| {
            let key = &caps[1];
            map.get(key)
                .map(|s| (*s).to_string())
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plural_rules_match_cldr() {
        assert_eq!(plural_form("en-US", 1), "one");
        assert_eq!(plural_form("en-US", 2), "other");
        assert_eq!(plural_form("fr-FR", 0), "one");
        assert_eq!(plural_form("ru-RU", 21), "one");
        assert_eq!(plural_form("ru-RU", 23), "few");
        assert_eq!(plural_form("ru-RU", 11), "many");
        assert_eq!(plural_form("ja-JP", 1), "other");
    }

    #[test]
    fn formats_placeholders_and_counts() {
        let v = serde_json::json!({"one": "{count} clip", "other": "{count} clips"});
        assert_eq!(text(Some(&v), "id", "en-US", &[("count", "1".into())]), "1 clip");
        assert_eq!(text(Some(&v), "id", "en-US", &[("count", "1200".into())]), "1,200 clips");
    }
}
