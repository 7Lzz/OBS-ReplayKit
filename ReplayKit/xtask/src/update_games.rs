// refreshes ReplayKit/resources/data/games.json from Discord's detectables catalog during builds, using ETag/Last-Modified caching so unchanged builds stay fast and warning instead of failing when offline

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::http::{self, ConditionalResponse};
use crate::layout::{BuildLayout, sha256_file_lower};

pub const SOURCE: &str = "https://cdn.discordapp.com/detectables/games.json";
const MAX_UPSTREAM_BYTES: usize = 32 * 1024 * 1024;
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_GAMES: usize = 30_000;

#[derive(Default, Serialize, Deserialize)]
struct CatalogCache {
    etag: Option<String>,
    last_modified: Option<String>,
    catalog_sha256: Option<String>,
}

fn write_warning(text: &str) {
    println!("\x1b[33mWARNING: {text}\x1b[0m");
}

fn has_disallowed_name_char(name: &str) -> bool {
    name.chars().any(|c| {
        let code = c as u32;
        code < 32 || (127..=159).contains(&code)
    })
}

fn valid_exe_rule(rule: &str) -> bool {
    if rule.contains("..") {
        return false;
    }
    let Some(stem) = rule.strip_suffix(".exe") else {
        return false;
    };
    let stem_len = stem.chars().count();
    if !(1..=396).contains(&stem_len) {
        return false;
    }
    !stem.chars().any(|c| {
        let code = c as u32;
        code < 32 || matches!(c, '*' | '?' | ':' | '"' | '<' | '>' | '|')
    })
}

fn is_hex_lower(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_digits_1_to_24(s: &str) -> bool {
    (1..=24).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

// mirrors tools/refresh_game_catalog.py 1:1: preserves existing entries/rules/steamIconHash and emits the exact format game_catalog.rs expects
pub fn refresh_games(previous: &[Value], upstream: &[Value]) -> Result<Vec<Value>, String> {
    let mut order: Vec<String> = Vec::with_capacity(previous.len());
    let mut games: HashMap<String, Value> = HashMap::with_capacity(previous.len());
    for game in previous {
        let id = game
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "Existing games.json entry is missing string id".to_string())?
            .to_string();
        if !games.contains_key(&id) {
            order.push(id.clone());
        }
        games.insert(id, game.clone());
    }

    let steam_id_re = Regex::new(r"^[1-9][0-9]{0,9}$").unwrap();
    let mut seen: HashSet<String> = HashSet::with_capacity(upstream.len());

    for entry in upstream {
        let game_id = entry
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "Upstream catalog entry is missing string id".to_string())?;
        if !is_digits_1_to_24(game_id) || !seen.insert(game_id.to_string()) {
            return Err(format!("Invalid or duplicate game ID: {game_id}"));
        }
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if name.is_empty() || name.chars().count() > 160 || has_disallowed_name_char(name) {
            continue;
        }

        let prior = games.get(game_id);
        let mut rules: Vec<String> = prior
            .and_then(|g| g.get("executables"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        if let Some(exes) = entry.get("executables").and_then(Value::as_array) {
            for exe in exes {
                if exe.get("os").and_then(Value::as_str) != Some("win32") {
                    continue;
                }
                if exe.get("is_launcher").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let Some(raw_name) = exe.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let rule = raw_name
                    .replace('\\', "/")
                    .to_lowercase()
                    .trim_start_matches('/')
                    .to_string();
                if valid_exe_rule(&rule) && !rules.iter().any(|r| r == &rule) {
                    rules.push(rule);
                }
            }
        }

        let mut obj = Map::new();
        obj.insert("id".into(), Value::String(game_id.to_string()));
        obj.insert("name".into(), Value::String(name.to_string()));
        obj.insert(
            "executables".into(),
            Value::Array(rules.into_iter().map(Value::String).collect()),
        );

        let icon = entry.get("icon_hash").and_then(Value::as_str).unwrap_or("");
        if is_hex_lower(icon, 32) {
            obj.insert("iconHash".into(), Value::String(icon.to_string()));
        }

        let mut steam_ids: HashSet<u32> = HashSet::new();
        if let Some(skus) = entry.get("third_party_skus").and_then(Value::as_array) {
            for sku in skus {
                if sku.get("distributor").and_then(Value::as_str) != Some("steam") {
                    continue;
                }
                let id_str = sku.get("id").and_then(Value::as_str).unwrap_or("");
                if steam_id_re.is_match(id_str)
                    && let Ok(parsed) = id_str.parse::<u32>()
                {
                    steam_ids.insert(parsed);
                }
            }
        }
        if steam_ids.len() == 1 {
            let app_id = *steam_ids.iter().next().unwrap();
            obj.insert("steamAppId".into(), json!(app_id));
            if let Some(p) = prior {
                let prior_app = p.get("steamAppId").and_then(Value::as_u64);
                let steam_icon = p.get("steamIconHash").and_then(Value::as_str).unwrap_or("");
                if prior_app == Some(app_id as u64) && is_hex_lower(steam_icon, 40) {
                    obj.insert("steamIconHash".into(), Value::String(steam_icon.to_string()));
                }
            }
        }

        if !games.contains_key(game_id) {
            order.push(game_id.to_string());
        }
        games.insert(game_id.to_string(), Value::Object(obj));
    }

    Ok(order.into_iter().filter_map(|id| games.remove(&id)).collect())
}

pub fn format_catalog(games: &[Value]) -> Result<Vec<u8>, String> {
    if games.len() > MAX_GAMES {
        return Err(format!("Catalog has {} games (limit {MAX_GAMES})", games.len()));
    }
    let mut out = String::with_capacity(games.len() * 110);
    out.push_str(r#"{"version":2,"source":"#);
    out.push_str(&serde_json::to_string(SOURCE).map_err(|e| e.to_string())?);
    out.push_str(r#","games":["#);
    out.push('\n');
    for (idx, game) in games.iter().enumerate() {
        if idx > 0 {
            out.push_str(",\n");
        }
        out.push_str(&serde_json::to_string(game).map_err(|e| e.to_string())?);
    }
    out.push_str("\n]}\n");
    let bytes = out.into_bytes();
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(format!(
            "Catalog is {} bytes (limit {MAX_CATALOG_BYTES})",
            bytes.len()
        ));
    }
    Ok(bytes)
}

fn load_cache(path: &Path) -> CatalogCache {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_cache(path: &Path, cache: &CatalogCache) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(cache) {
        let _ = fs::write(path, text);
    }
}

pub fn update(layout: &BuildLayout, force: bool) -> Result<bool, String> {
    let catalog_path = layout.kit_root.join("resources/data/games.json");
    let existing_bytes = fs::read(&catalog_path)
        .map_err(|e| format!("Could not read {}: {e}", catalog_path.display()))?;
    let existing_doc: Value = serde_json::from_slice(&existing_bytes)
        .map_err(|e| format!("Could not parse {}: {e}", catalog_path.display()))?;
    let previous = existing_doc
        .get("games")
        .and_then(Value::as_array)
        .ok_or_else(|| "Existing games.json is missing games array".to_string())?;

    let cache_path = layout.cache.join("games-catalog.json");
    let current_sha = sha256_file_lower(&catalog_path).ok();
    let cache = load_cache(&cache_path);
    let cache_valid = !force
        && current_sha.is_some()
        && cache.catalog_sha256.as_deref() == current_sha.as_deref();

    let (etag_req, lm_req) = if cache_valid {
        (cache.etag.as_deref(), cache.last_modified.as_deref())
    } else {
        (None, None)
    };

    let resp = http::get_bytes_conditional(SOURCE, 15_000, MAX_UPSTREAM_BYTES, etag_req, lm_req)?;
    let (upstream_bytes, resp_etag, resp_lm) = match resp {
        ConditionalResponse::NotModified => {
            println!("Game catalog is up to date ({} games).", previous.len());
            return Ok(false);
        }
        ConditionalResponse::Modified {
            bytes,
            etag,
            last_modified,
        } => (bytes, etag, last_modified),
    };

    let upstream_doc: Value = serde_json::from_slice(&upstream_bytes)
        .map_err(|e| format!("Could not parse upstream catalog: {e}"))?;
    let upstream = upstream_doc
        .as_array()
        .ok_or_else(|| "Upstream catalog root is not a JSON array".to_string())?;
    let min_expected = ((previous.len() as f64) * 0.9) as usize;
    if upstream.len() < min_expected || upstream.len() > MAX_GAMES {
        return Err(format!(
            "Unexpected upstream catalog size: {} (existing has {})",
            upstream.len(),
            previous.len()
        ));
    }

    let merged = refresh_games(previous, upstream)?;
    let payload = format_catalog(&merged)?;

    let changed = payload != existing_bytes;
    if changed {
        let tmp = catalog_path.with_extension("json.tmp");
        fs::write(&tmp, &payload)
            .map_err(|e| format!("Could not write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &catalog_path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Could not replace {}: {e}", catalog_path.display())
        })?;
        let icons = merged.iter().filter(|g| g.get("iconHash").is_some()).count();
        let steam = merged.iter().filter(|g| g.get("steamAppId").is_some()).count();
        println!(
            "Updated resources\\data\\games.json ({} -> {} games, {icons} Discord icons, {steam} Steam App IDs).",
            previous.len(),
            merged.len()
        );
    } else {
        println!("Game catalog is up to date ({} games).", merged.len());
    }

    let new_sha = sha256_file_lower(&catalog_path).ok();
    save_cache(
        &cache_path,
        &CatalogCache {
            etag: resp_etag,
            last_modified: resp_lm,
            catalog_sha256: new_sha,
        },
    );
    Ok(changed)
}

// build pipeline entry point: checks and updates automatically, warning instead of failing when offline or upstream rejects
pub fn run_for_build(layout: &BuildLayout) {
    if let Err(err) = update(layout, false) {
        write_warning(&format!(
            "Could not refresh resources\\data\\games.json ({err}); keeping existing catalog."
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_preserves_prior_rules_and_steam_icon_and_formats_identically() {
        let previous = vec![json!({
            "id": "1001",
            "name": "Old Name",
            "executables": ["legacy/old.exe", "game.exe"],
            "iconHash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "steamAppId": 730,
            "steamIconHash": "0123456789abcdef0123456789abcdef01234567"
        })];
        let upstream = vec![
            json!({
                "id": "1001",
                "name": "  Counter-Strike 2 ",
                "icon_hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "executables": [
                    { "os": "linux", "name": "cs2_linux" },
                    { "os": "win32", "name": "launcher.exe", "is_launcher": true },
                    { "os": "win32", "name": "\\Game\\Bin\\CS2.EXE" },
                    { "os": "win32", "name": "game.exe" },
                    { "os": "win32", "name": "../escape.exe" }
                ],
                "third_party_skus": [
                    { "distributor": "steam", "id": "730" }
                ]
            }),
            json!({
                "id": "1002",
                "name": "New Game",
                "icon_hash": "not-valid-hex",
                "executables": [
                    { "os": "win32", "name": "newgame.exe" }
                ],
                "third_party_skus": [
                    { "distributor": "steam", "id": "10" },
                    { "distributor": "steam", "id": "20" }
                ]
            }),
        ];

        let merged = refresh_games(&previous, &upstream).unwrap();
        assert_eq!(merged.len(), 2);
        assert_eq!(
            merged[0],
            json!({
                "id": "1001",
                "name": "Counter-Strike 2",
                "executables": ["legacy/old.exe", "game.exe", "game/bin/cs2.exe"],
                "iconHash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "steamAppId": 730,
                "steamIconHash": "0123456789abcdef0123456789abcdef01234567"
            })
        );
        // ambiguous steam IDs and invalid icon hash omitted
        assert_eq!(
            merged[1],
            json!({
                "id": "1002",
                "name": "New Game",
                "executables": ["newgame.exe"]
            })
        );

        let text = String::from_utf8(format_catalog(&merged).unwrap()).unwrap();
        assert!(text.starts_with(
            "{\"version\":2,\"source\":\"https://cdn.discordapp.com/detectables/games.json\",\"games\":[\n"
        ));
        assert!(text.ends_with("\n]}\n"));
        assert_eq!(text.lines().count(), 4);
    }

    #[test]
    fn refresh_rejects_duplicate_or_invalid_ids() {
        let dup = vec![
            json!({ "id": "123", "name": "A", "executables": [] }),
            json!({ "id": "123", "name": "B", "executables": [] }),
        ];
        assert!(refresh_games(&[], &dup).is_err());

        let bad = vec![json!({ "id": "abc", "name": "A", "executables": [] })];
        assert!(refresh_games(&[], &bad).is_err());
    }
}
