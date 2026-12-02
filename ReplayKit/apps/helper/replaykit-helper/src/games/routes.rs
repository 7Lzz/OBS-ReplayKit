// The routes of the game library, search, icons and the game a clip is filed under
use crate::clips::{clip_folder_worker, library, screenshots};
use crate::games::{catalog_artwork, clip_games, game_catalog};
use crate::http::{RouteRequest, response};
use crate::locales;
use serde_json::{Value, json};
use std::path::PathBuf;

const PATHS: &[&str] = &["/games/library", "/games/search", "/games/icon", "/games/set", "/games/reset", "/games/mix"];

pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    if !PATHS.contains(&path.as_str()) {
        return None;
    }
    if let Err(e) = answer(r, &path) {
        if !e.is_empty() {
            crate::log::write(&format!("game route {path}: {e}"));
        }
        response::send_json(r.stream, 400, &json!({ "ok": false, "message": locales::message("clips.gameDetailsCouldNotBeRead", &[]) }));
    }
    Some(false)
}

fn answer(r: &mut RouteRequest<'_>, path: &str) -> Result<(), String> {
    if path == "/games/set" || path == "/games/reset" || path == "/games/mix" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Ok(());
        }
        let screenshot = r.q_flag("screenshot");
        let version = r.q("v", "");
        let file: Option<PathBuf> = if screenshot {
            screenshots::resolve(&r.q("file", ""), &version)
        } else {
            library::resolve_safe_clip_path(&r.q("file", "")).map(|p| p.full)
        };
        let Some(file) = file.filter(|f| f.is_file()) else { return Err(locales::message("common.clipNotFound2", &[])) };
        let mut result = json!({ "ok": true });
        if path == "/games/reset" {
            clip_games::reset(&file)?;
        } else if path == "/games/mix" {
            result["capture"] = mix(&file, &version, r.body())?;
        } else {
            clip_games::correct(&file, &r.q("id", ""), &r.q("name", ""), 0.0, &r.q("universe", ""))?;
        }
        // a clip given another game is filed in the folder of that game
        if !screenshot {
            clip_folder_worker::poke();
        }
        response::send_json(r.stream, 200, &result);
        return Ok(());
    }
    if r.method() != "GET" {
        response::send_plain(r.stream, 405, "GET required");
        return Ok(());
    }
    match path {
        "/games/library" => {
            let library = clip_games::library()?;
            response::send_json(r.stream, 200, &library);
        }
        "/games/search" => {
            let games = game_catalog::search(&r.q("q", ""))?;
            response::send_json(r.stream, 200, &json!({ "ok": true, "games": games }));
        }
        _ => {
            let id = r.q("id", "");
            let mut icon = game_catalog::icon_bytes(&id).map(|b| (b, "image/png"));
            if icon.is_none() && r.q_flag("catalog") {
                icon = catalog_artwork::get(&id);
            }
            match icon {
                None => response::send_text(r.stream, 404, "Not Found", "Game icon unavailable.", "text/plain; charset=utf-8"),
                Some((bytes, kind)) => {
                    let headers = response::no_store_headers(&[("Content-Type", kind)]);
                    response::send_bytes(r.stream, 200, "OK", &headers, &bytes);
                }
            }
        }
    }
    Ok(())
}

fn optional_string(v: Option<&Value>) -> bool {
    v.is_none_or(|t| t.is_string() || t.is_null())
}

fn mix(file: &std::path::Path, version: &str, body: &str) -> Result<Value, String> {
    if body.is_empty() || body.len() > 2048 {
        return Err(String::new());
    }
    let edit: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    if has_duplicate_keys(body) {
        return Err(String::new());
    }
    if !edit.get("action").is_some_and(Value::is_string) || !optional_string(edit.get("id")) || !optional_string(edit.get("name")) {
        return Err(String::new());
    }
    let text = |k: &str| edit.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    clip_games::edit_mix(file, version, &text("action"), &text("id"), &text("name"))
}

// the edit is refused when any object carries a key twice, so the two halves of a request can never disagree about it
fn has_duplicate_keys(body: &str) -> bool {
    struct NoDupValue;
    impl<'de> serde::de::Deserialize<'de> for NoDupValue {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = NoDupValue;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a json value without duplicate keys")
                }
                fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<NoDupValue>()?.is_some() {}
                    Ok(NoDupValue)
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut seen = std::collections::HashSet::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if !seen.insert(key) {
                            return Err(serde::de::Error::custom("duplicate key"));
                        }
                        let _: NoDupValue = map.next_value()?;
                    }
                    Ok(NoDupValue)
                }
            }
            deserializer.deserialize_any(V)
        }
    }
    struct RootObject;
    impl<'de> serde::de::Visitor<'de> for RootObject {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut seen = std::collections::HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key) {
                    return Err(serde::de::Error::custom("duplicate key"));
                }
                let _: NoDupValue = map.next_value()?;
            }
            Ok(())
        }
    }
    let mut de = serde_json::Deserializer::from_str(body);
    serde::Deserializer::deserialize_map(&mut de, RootObject).and_then(|()| de.end()).is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_keys_detected_in_mix_body() {
        assert!(!has_duplicate_keys(r#"{"action":"add","id":"100","name":null}"#));
        assert!(has_duplicate_keys(r#"{"action":"add","action":"remove"}"#));
        assert!(has_duplicate_keys("[1,2,3]"));
    }

    #[test]
    fn optional_string_accepts_absent_null_and_string() {
        assert!(optional_string(None));
        assert!(optional_string(Some(&Value::Null)));
        assert!(optional_string(Some(&json!("abc"))));
        assert!(!optional_string(Some(&json!(123))));
        assert!(!optional_string(Some(&json!(true))));
    }
}
