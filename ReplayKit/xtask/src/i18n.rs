// validate and package ReplayKit's message catalogs (1:1 port of tools/i18n/messages.py)

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use replaykit_shared::values::LANGUAGE_SUPPORTED_CODES;
use serde::Deserialize;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

use crate::layout::{BuildLayout, collect_files_recursive, sha256_bytes};

/// parses json while rejecting duplicate object keys at any nesting level
fn read_unique_json(path: &Path) -> Result<Value, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    parse_unique_json(&raw).map_err(|e| format!("{}: {e}", path.display()))
}

fn parse_unique_json(raw: &str) -> Result<Value, String> {
    let mut de = serde_json::Deserializer::from_str(raw);
    let val = UniqueValue::deserialize(&mut de).map_err(|e| e.to_string())?.0;
    de.end().map_err(|e| e.to_string())?;
    Ok(val)
}

struct UniqueValue(Value);

impl<'de> de::Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = UniqueValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any valid JSON value")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(v.into())))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(v.into())))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                let n = serde_json::Number::from_f64(v)
                    .ok_or_else(|| de::Error::custom("non-finite float"))?;
                Ok(UniqueValue(Value::Number(n)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(v)))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut vec = Vec::new();
                while let Some(elem) = seq.next_element::<UniqueValue>()? {
                    vec.push(elem.0);
                }
                Ok(UniqueValue(Value::Array(vec)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut obj = Map::new();
                while let Some((k, v)) = map.next_entry::<String, UniqueValue>()? {
                    if obj.contains_key(&k) {
                        return Err(de::Error::custom(format!("duplicate key '{k}'")));
                    }
                    obj.insert(k, v.0);
                }
                Ok(UniqueValue(Value::Object(obj)))
            }
        }
        deserializer.deserialize_any(UniqueVisitor)
    }
}

fn canonical_sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let mut sorted = Map::new();
            for (k, v) in entries {
                sorted.insert(k.clone(), canonical_sorted(v));
            }
            Value::Object(sorted)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_sorted).collect()),
        other => other.clone(),
    }
}

fn write_sorted_json(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let sorted = canonical_sorted(value);
    let output = format!(
        "{}\n",
        serde_json::to_string_pretty(&sorted)
            .map_err(|e| format!("Could not serialize JSON: {e}"))?
    );
    if let Ok(existing) = fs::read_to_string(path)
        && existing == output
    {
        return Ok(());
    }
    fs::write(path, output.as_bytes())
        .map_err(|e| format!("Could not write {}: {e}", path.display()))
}

fn languages() -> Vec<&'static str> {
    LANGUAGE_SUPPORTED_CODES.split(',').collect()
}

fn plural_categories(language: &str) -> Option<&'static [&'static str]> {
    match language.split('-').next().unwrap_or("") {
        "en" | "de" => Some(&["one", "other"]),
        "es" | "fr" | "pt" => Some(&["one", "many", "other"]),
        "ja" | "zh" => Some(&["other"]),
        "ru" => Some(&["one", "few", "many", "other"]),
        _ => None,
    }
}

/// matches python's hashlib.sha256(json.dumps(text, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()).hexdigest()[:16]
pub fn revision(text: &Value) -> String {
    let sorted = canonical_sorted(text);
    let serialized = serde_json::to_string(&sorted).unwrap_or_default();
    sha256_bytes(serialized.as_bytes())[..16].to_string()
}

fn find_placeholders(re: &Regex, text: &str) -> Vec<String> {
    let mut names: Vec<String> = re.find_iter(text).map(|m| m.as_str().to_string()).collect();
    names.sort();
    names
}

fn problem(
    text: &Value,
    plural: bool,
    language: &str,
    expected_placeholders: Option<&[String]>,
    placeholder_re: &Regex,
) -> Option<&'static str> {
    let variants: Vec<&Value> = if plural {
        let Some(obj) = text.as_object() else {
            return Some("wrong plural categories");
        };
        let Some(expected_cats) = plural_categories(language) else {
            return Some("wrong plural categories");
        };
        let expected_set: BTreeSet<&str> = expected_cats.iter().copied().collect();
        let actual_set: BTreeSet<&str> = obj.keys().map(|k| k.as_str()).collect();
        if actual_set != expected_set {
            return Some("wrong plural categories");
        }
        obj.values().collect()
    } else {
        if !text.is_string() {
            return Some("expected plain text");
        }
        vec![text]
    };

    for variant in variants {
        let Some(s) = variant.as_str() else {
            return Some("expected non-empty text without HTML");
        };
        if s.trim().is_empty() || s.contains('<') || s.contains('>') {
            return Some("expected non-empty text without HTML");
        }
        if let Some(expected) = expected_placeholders {
            let actual = find_placeholders(placeholder_re, s);
            if actual.as_slice() != expected {
                return Some("placeholders differ");
            }
        }
    }
    None
}

fn line_number(source: &str, byte_offset: usize) -> usize {
    source[..byte_offset].bytes().filter(|&b| b == b'\n').count() + 1
}

fn collect_glob_ext(dir: &Path, recursive: bool, exts: &[&str]) -> Result<Vec<PathBuf>, String> {
    let files = if recursive {
        collect_files_recursive(dir)?
    } else if dir.is_dir() {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir)
            .map_err(|e| format!("Could not read {}: {e}", dir.display()))?
        {
            let entry = entry.map_err(|e| format!("Could not read {}: {e}", dir.display()))?;
            if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                out.push(entry.path());
            }
        }
        out.sort();
        out
    } else {
        Vec::new()
    };
    Ok(files
        .into_iter()
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| exts.iter().any(|want| e.eq_ignore_ascii_case(want)))
                .unwrap_or(false)
        })
        .collect())
}

fn check_references(
    kit_root: &Path,
    catalog: &Map<String, Value>,
) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    paths.extend(collect_glob_ext(&kit_root.join("ui/pages"), false, &["html"])?);
    paths.extend(collect_glob_ext(&kit_root.join("ui/pages"), false, &["js"])?);
    paths.extend(collect_glob_ext(&kit_root.join("ui/partials"), false, &["html", "js"])?);
    paths.extend(collect_glob_ext(&kit_root.join("apps/setup/src"), true, &["rs"])?);
    paths.extend(collect_glob_ext(&kit_root.join("apps/setup"), false, &["html"])?);
    paths.extend(collect_glob_ext(&kit_root.join("apps/helper"), true, &["rs"])?);
    paths.extend(collect_glob_ext(&kit_root.join("plugins/replaykit/src"), true, &["cpp"])?);
    paths.extend(collect_glob_ext(&kit_root.join("plugins/replaykit/src"), true, &["hpp"])?);

    let call_re = Regex::new(
        r#"\b(RK_MH?|locales::message|setup_locale::message|setup_locale::pair|setup_locale::error|TrMessage|replaykit_message)\(\s*"([^"]+)""#,
    )
    .unwrap();
    let any_call_re = Regex::new(
        r"\b(?:RK_MH?|locales::message|setup_locale::message|setup_locale::pair|setup_locale::error|TrMessage|replaykit_message)\(",
    )
    .unwrap();
    let attr_re = Regex::new(
        r#"\bdata-i18n(?:-title|-placeholder|-aria-label|-data-tooltip|-alt)?\s*=\s*(?:"([^"]+)"|'([^']+)')"#,
    )
    .unwrap();
    // the english-keyed lookups the messages replaced; one that comes back would show english text again
    let legacy_re = Regex::new(r"\b(?:RK_T|(?:Locales|SetupLocale)\.T|Tr)\(").unwrap();

    let mut used = BTreeSet::new();
    let mut errors = Vec::new();

    for path in paths {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "helper-endpoint.js")
        {
            continue;
        }
        let rel = path
            .strip_prefix(kit_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
        let source = raw.strip_prefix('\u{feff}').unwrap_or(&raw);

        if let Some(m) = legacy_re.find(source) {
            errors.push(format!(
                "{rel}:{}: text must use a message ID",
                line_number(source, m.start())
            ));
        }

        // an id the checker cannot read could name a message that does not exist, which would show the raw id as text
        for m in any_call_re.find_iter(source) {
            let before = &source[..m.start()];
            if before.ends_with("QString ")
                || before.ends_with("function ")
                || before.ends_with("fn ")
            {
                continue;
            }
            let after = source[m.end()..].trim_start();
            if !after.starts_with('"') {
                errors.push(format!(
                    "{rel}:{}: a message ID must be written out, not computed",
                    line_number(source, m.start())
                ));
            }
        }

        for cap in call_re.captures_iter(source) {
            let func = &cap[1];
            let ident = &cap[2];
            used.insert(ident.to_string());
            let Some(entry) = catalog.get(ident) else {
                errors.push(format!(
                    "{rel}:{}: unknown message {ident}",
                    line_number(source, cap.get(0).unwrap().start())
                ));
                continue;
            };
            if entry.get("text").is_some_and(|t| t.is_object())
                && !matches!(
                    func,
                    "RK_M"
                        | "RK_MH"
                        | "locales::message"
                        | "setup_locale::message"
                        | "setup_locale::pair"
                        | "setup_locale::error"
                )
            {
                errors.push(format!(
                    "{rel}: plural message {ident} requires RK_M, locales::message or setup_locale::message with a numeric count"
                ));
            }
        }

        for cap in attr_re.captures_iter(source) {
            let ident = cap.get(1).or_else(|| cap.get(2)).unwrap().as_str();
            used.insert(ident.to_string());
            let Some(entry) = catalog.get(ident) else {
                errors.push(format!(
                    "{rel}:{}: unknown message {ident}",
                    line_number(source, cap.get(0).unwrap().start())
                ));
                continue;
            };
            if entry.get("text").is_some_and(|t| t.is_object()) {
                errors.push(format!(
                    "{rel}: plural message {ident} requires RK_M, locales::message or setup_locale::message with a numeric count"
                ));
            }
        }
    }

    let mut unused: Vec<&String> = catalog
        .keys()
        .filter(|k| !used.contains(k.as_str()))
        .collect();
    unused.sort();
    for ident in unused {
        errors.push(format!("en-US {ident}: unused message"));
    }

    Ok(errors)
}

pub fn compile_messages(layout: &BuildLayout, destination: Option<&Path>) -> Result<(), String> {
    let source_dir = layout.kit_root.join("resources").join("locale").join("messages");
    let catalog_val = read_unique_json(&source_dir.join("en-US.json"))?;
    let catalog = catalog_val
        .as_object()
        .ok_or("en-US.json must be a JSON object")?;
    let codes = languages();
    let mut errors = Vec::new();

    let mut on_disk = BTreeSet::new();
    for entry in fs::read_dir(&source_dir)
        .map_err(|e| format!("Could not read {}: {e}", source_dir.display()))?
    {
        let entry = entry.map_err(|e| format!("Could not read {}: {e}", source_dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            on_disk.insert(stem.to_string());
        }
    }
    let expected_codes: BTreeSet<String> = codes.iter().map(|c| (*c).to_string()).collect();
    if on_disk != expected_codes {
        errors.push("message catalogs must match the supported languages".to_string());
    }

    let id_re = Regex::new(r"^[a-z][a-zA-Z0-9]*(?:\.[a-z][a-zA-Z0-9]*)+$").unwrap();
    let obs_key_re = Regex::new(r"^[a-zA-Z0-9_.-]+$").unwrap();
    let placeholder_re = Regex::new(r"\{[a-zA-Z0-9_]+\}").unwrap();

    for (ident, entry) in catalog {
        let Some(obj) = entry.as_object() else {
            return Err(format!("{ident}: expected a stable ID, text and translator context"));
        };
        let keys: BTreeSet<&str> = obj.keys().map(|k| k.as_str()).collect();
        let valid_keys = (keys.len() == 2 && keys.contains("text") && keys.contains("context"))
            || (keys.len() == 3
                && keys.contains("text")
                && keys.contains("context")
                && keys.contains("obsKey"));
        let context_ok = obj
            .get("context")
            .and_then(|c| c.as_str())
            .is_some_and(|c| !c.trim().is_empty());
        if !id_re.is_match(ident) || !valid_keys || !context_ok {
            return Err(format!("{ident}: expected a stable ID, text and translator context"));
        }
        let text = &obj["text"];
        if let Some(obs_key) = obj.get("obsKey")
            && (!obs_key.is_string()
                || !obs_key_re.is_match(obs_key.as_str().unwrap())
                || !text.is_string())
        {
            return Err(format!("{ident}: invalid OBS message key"));
        }
        let plural = text.is_object();
        if let Some(issue) = problem(text, plural, "en-US", None, &placeholder_re) {
            return Err(format!("{ident}: {issue}"));
        }
        if let Some(plural_map) = text.as_object() {
            let other = plural_map["other"].as_str().unwrap();
            let other_ph = find_placeholders(&placeholder_re, other);
            if plural_map
                .values()
                .any(|v| find_placeholders(&placeholder_re, v.as_str().unwrap()) != other_ph)
            {
                return Err(format!("{ident}: English plural placeholders differ"));
            }
            if !other.contains("{count}") {
                return Err(format!("{ident}: plurals require {{count}}"));
            }
        }
    }

    let mut result: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut en_out = Map::new();
    for (ident, entry) in catalog {
        en_out.insert(ident.clone(), entry["text"].clone());
    }
    result.insert("en-US".to_string(), en_out);

    for &code in &codes {
        if code == "en-US" {
            continue;
        }
        let path = source_dir.join(format!("{code}.json"));
        let translated_val = if path.is_file() {
            read_unique_json(&path)?
        } else {
            Value::Object(Map::new())
        };
        let translated = translated_val
            .as_object()
            .ok_or_else(|| format!("{code}.json must be a JSON object"))?;
        let mut lang_out = Map::new();

        let mut extra: Vec<&String> = translated
            .keys()
            .filter(|k| !catalog.contains_key(k.as_str()))
            .collect();
        extra.sort();
        for ident in extra {
            errors.push(format!("{code} {ident}: unused message"));
        }

        for (ident, entry) in catalog {
            let english = &entry["text"];
            let rev = revision(english);
            let item = translated.get(ident).and_then(|v| v.as_object());
            let valid_item = item.is_some_and(|m| {
                m.len() == 2
                    && m.contains_key("source")
                    && m.contains_key("text")
                    && m.get("source").and_then(|s| s.as_str()) == Some(rev.as_str())
            });
            if !valid_item {
                let ctx = entry["context"].as_str().unwrap_or("");
                errors.push(format!(
                    "{code} {ident}: translate or review English {english} (source {rev}; {ctx})"
                ));
                continue;
            }
            let item = item.unwrap();
            let plural = english.is_object();
            let base_str = if plural {
                english["other"].as_str().unwrap()
            } else {
                english.as_str().unwrap()
            };
            let placeholders = find_placeholders(&placeholder_re, base_str);
            if let Some(issue) = problem(
                &item["text"],
                plural,
                code,
                Some(&placeholders),
                &placeholder_re,
            ) {
                errors.push(format!("{code} {ident}: {issue}"));
                continue;
            }
            lang_out.insert(ident.clone(), item["text"].clone());
        }
        result.insert(code.to_string(), lang_out);
    }

    errors.extend(check_references(&layout.kit_root, catalog)?);
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }

    if let Some(dest) = destination {
        for (code, messages) in result {
            write_sorted_json(&dest.join(format!("{code}.json")), &Value::Object(messages))?;
        }
    }
    println!(
        "Validated {} message IDs across {} languages.",
        catalog.len(),
        codes.len()
    );
    Ok(())
}

/// writes the english catalog and the page runtime as scripts beside the dock pages, for a dock opened from disk before the helper answers
pub fn write_dock_scripts(layout: &BuildLayout, directory: &Path) -> Result<(), String> {
    let source_dir = layout.kit_root.join("resources").join("locale").join("messages");
    let catalog_val = read_unique_json(&source_dir.join("en-US.json"))?;
    let catalog = catalog_val
        .as_object()
        .ok_or("en-US.json must be a JSON object")?;
    let mut en_map = Map::new();
    for (ident, entry) in catalog {
        en_map.insert(ident.clone(), entry["text"].clone());
    }
    let sorted = canonical_sorted(&Value::Object(en_map));
    let mut english = serde_json::to_string(&sorted)
        .map_err(|e| format!("Could not serialize English messages: {e}"))?;
    // escape < so no message can close the script it is loaded as
    english = english.replace('<', "\\u003c");

    let i18n_html_path = layout.kit_root.join("ui/partials/_i18n.html");
    let i18n_html = fs::read_to_string(&i18n_html_path)
        .map_err(|e| format!("Could not read {}: {e}", i18n_html_path.display()))?;
    let script_re = Regex::new(r"(?s)<script>(.*?)</script>").unwrap();
    let runtime = script_re
        .captures(&i18n_html)
        .and_then(|c| c.get(1))
        .ok_or("ui/partials/_i18n.html holds no runtime script")?
        .as_str()
        .trim();

    fs::create_dir_all(directory)
        .map_err(|e| format!("Could not create {}: {e}", directory.display()))?;
    fs::write(
        directory.join("messages-en.js"),
        format!("window.RK_LANG=\"en-US\";window.RK_MESSAGES={english};\n").as_bytes(),
    )
    .map_err(|e| format!("Could not write messages-en.js: {e}"))?;
    fs::write(
        directory.join("i18n-runtime.js"),
        format!("{runtime}\n").as_bytes(),
    )
    .map_err(|e| format!("Could not write i18n-runtime.js: {e}"))?;
    Ok(())
}

fn read_obs_ini(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(bytes) = fs::read(path) else {
        return out;
    };
    let text = String::from_utf8_lossy(&bytes);
    let line_re = Regex::new(r#"^([A-Za-z0-9_.-]+)="(.*)"\s*$"#).unwrap();
    for line in text.lines() {
        if let Some(cap) = line_re.captures(line.trim()) {
            out.insert(cap[1].to_string(), cap[2].replace("\\\"", "\""));
        }
    }
    out
}

fn strip_accelerator(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '&' {
            if chars.peek() == Some(&'&') {
                chars.next();
                out.push('&');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn seed_obs(layout: &BuildLayout, directory: &Path) -> Result<(), String> {
    let source_dir = layout.kit_root.join("resources").join("locale").join("messages");
    let catalog_val = read_unique_json(&source_dir.join("en-US.json"))?;
    let catalog = catalog_val
        .as_object()
        .ok_or("en-US.json must be a JSON object")?;
    let placeholder_re = Regex::new(r"\{[a-zA-Z0-9_]+\}").unwrap();
    let english_ini = read_obs_ini(&directory.join("en-US.ini"));

    for code in languages() {
        if code == "en-US" {
            continue;
        }
        let path = source_dir.join(format!("{code}.json"));
        let mut messages = read_unique_json(&path)?
            .as_object()
            .cloned()
            .ok_or_else(|| format!("{code}.json must be a JSON object"))?;
        let obs = read_obs_ini(&directory.join(format!("{code}.ini")));
        for (ident, entry) in catalog {
            let Some(key) = entry.get("obsKey").and_then(|v| v.as_str()) else {
                continue;
            };
            if messages.contains_key(ident) {
                continue;
            }
            let en_text = entry["text"].as_str().unwrap_or("");
            let obs_en = english_ini.get(key).map(|s| s.as_str()).unwrap_or("");
            if strip_accelerator(obs_en).trim() != en_text {
                return Err(format!(
                    "{ident}: the OBS message {key} does not match the English source"
                ));
            }
            let raw = obs.get(key).map(|s| s.as_str()).unwrap_or("");
            let text = strip_accelerator(raw).trim().to_string();
            let val = Value::String(text.clone());
            let ph = find_placeholders(&placeholder_re, en_text);
            if problem(&val, false, code, Some(&ph), &placeholder_re).is_none() {
                let mut item = Map::new();
                item.insert("source".to_string(), Value::String(revision(&entry["text"])));
                item.insert("text".to_string(), val);
                messages.insert(ident.clone(), Value::Object(item));
            }
        }
        write_sorted_json(&path, &Value::Object(messages))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_json_key_is_rejected() {
        let err = parse_unique_json(r#"{"a": 1, "a": 2}"#).unwrap_err();
        assert!(err.contains("duplicate key 'a'"));
    }

    #[test]
    fn strip_accelerator_matches_python() {
        assert_eq!(strip_accelerator("&File"), "File");
        assert_eq!(strip_accelerator("Save && &Exit"), "Save & Exit");
    }

    #[test]
    fn real_catalogs_validate_cleanly() {
        let layout = BuildLayout::discover().unwrap();
        compile_messages(&layout, None).unwrap();
    }
}
