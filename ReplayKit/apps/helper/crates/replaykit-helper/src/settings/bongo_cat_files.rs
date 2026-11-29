// the Bango Cat folder beside obs64.exe as the overlay preview needs it: every readable mode with
// its config and model bakes, and its PNG pictures served one by one
use crate::settings::bridge;
use crate::state::constants;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

fn root_dir() -> PathBuf {
    let base = constants::resolve_obs_exe()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_default();
    base.join("Bango Cat")
}

fn read_json(path: &Path) -> Option<Map<String, Value>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    serde_json::from_str::<Value>(clean)
        .ok()
        .and_then(|v| v.as_object().cloned())
}

fn relative(root: &Path, full: &Path) -> String {
    let r = root.to_string_lossy();
    let f = full.to_string_lossy();
    let rel = f.strip_prefix(r.as_ref()).unwrap_or(&f);
    rel.trim_start_matches(['\\', '/']).replace('\\', "/")
}

// a model folder as the plugin reads it (its first *.model3.json); the bake is named by the MD5 of
// the moc3, the same name replaykit.dll looks for
fn model(root: &Path, folder: &Path) -> Option<Value> {
    if !folder.is_dir() {
        return None;
    }
    let mut candidates: Vec<PathBuf> = fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().ends_with(".model3.json"))
        })
        .collect();
    candidates.sort_by(|a, b| {
        a.to_string_lossy()
            .to_ascii_lowercase()
            .cmp(&b.to_string_lossy().to_ascii_lowercase())
    });
    let setting = candidates.into_iter().next()?;
    let obj = read_json(&setting)?;
    let refs = obj.get("FileReferences")?.as_object()?;
    let moc = refs.get("Moc")?.as_str()?;
    let texture = refs
        .get("Textures")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)?;
    if moc.is_empty() || texture.is_empty() {
        return None;
    }
    let moc_path = folder.join(moc);
    if !moc_path.is_file() {
        return None;
    }
    let md5 = bridge::md5_file_hex(&moc_path).ok()?;
    let blink_ids = obj
        .get("Groups")
        .and_then(Value::as_array)
        .and_then(|groups| {
            groups.iter().find(|g| {
                g.get("Target").and_then(Value::as_str) == Some("Parameter")
                    && g.get("Name").and_then(Value::as_str) == Some("EyeBlink")
            })
        })
        .and_then(|g| g.get("Ids"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    Some(json!({
        "bake": md5,
        "texture": relative(root, &folder.join(texture)),
        "blinkIds": Value::Array(blink_ids),
    }))
}

fn has_invalid_filename_chars(name: &str) -> bool {
    name.chars().any(|c| {
        (c as u32) < 32 || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    })
}

pub fn manifest() -> Value {
    let root = root_dir();
    let mut modes = Vec::new();
    let model_paths = read_json(&root.join("mode").join("config.json"))
        .and_then(|m| m.get("ModelPath").and_then(Value::as_array).cloned())
        .unwrap_or_default();

    for token in model_paths {
        let Some(name) = token.as_str() else { continue };
        if name.is_empty() || has_invalid_filename_chars(name) {
            continue;
        }
        let dir = root.join("mode").join(name);
        let Some(config) = read_json(&dir.join("config.json")) else {
            continue;
        };
        let model_at = |key: &str| -> Value {
            config
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .and_then(|rel| model(&root, &dir.join(rel)))
                .unwrap_or(Value::Null)
        };

        let mut files: Vec<String> = Vec::new();
        for k in ["BackgroundImageName", "CatBackgroundImageName"] {
            if let Some(s) = config.get(k).and_then(Value::as_str)
                && !s.is_empty()
            {
                files.push(s.to_string());
            }
        }
        let key_folder = config
            .get("KeysImagePath")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !key_folder.is_empty()
            && let Some(arr) = config.get("KeysImageName").and_then(Value::as_array)
        {
            for item in arr {
                if let Some(s) = item.as_str()
                    && !s.is_empty()
                {
                    files.push(format!("{key_folder}/{s}"));
                }
            }
        }

        let mut seen = HashSet::new();
        let mut md5_map = Map::new();
        for rel in files {
            if !seen.insert(rel.clone()) {
                continue;
            }
            let full = dir.join(rel.replace('/', "\\"));
            if let Ok(meta) = fs::metadata(&full)
                && meta.is_file()
                && meta.len() <= 16 * 1024 * 1024
                && let Ok(hash) = bridge::md5_file_hex(&full)
            {
                md5_map.insert(rel, Value::String(hash));
            }
        }

        modes.push(json!({
            "name": name,
            "config": Value::Object(config.clone()),
            "md5": Value::Object(md5_map),
            "cat": model_at("CatModelPath"),
            "left": model_at("ModelLeftHandModelPath"),
            "right": model_at("ModelRightHandModelPath"),
        }));
    }

    let face = read_json(&root.join("face").join("config.json"))
        .map(Value::Object)
        .unwrap_or_else(|| json!({}));

    json!({
        "ok": !modes.is_empty(),
        "modes": Value::Array(modes),
        "face": face,
    })
}

// a PNG inside the Bango Cat folder, or None; anything that resolves outside it is refused
pub fn picture(relative_path: &str) -> Option<PathBuf> {
    if relative_path.is_empty() || !relative_path.to_ascii_lowercase().ends_with(".png") {
        return None;
    }
    if relative_path.contains("..") || relative_path.contains(':') {
        return None;
    }
    let root = fs::canonicalize(root_dir()).ok()?;
    let full = fs::canonicalize(root.join(relative_path.replace('/', "\\"))).ok()?;
    let root_s = format!("{}\\", root.to_string_lossy().trim_end_matches('\\'));
    if full
        .to_string_lossy()
        .to_ascii_lowercase()
        .starts_with(&root_s.to_ascii_lowercase())
        && full.is_file()
    {
        Some(full)
    } else {
        None
    }
}
