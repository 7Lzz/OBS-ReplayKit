// unsaved edits of the clip editor, one per clip, keyed by normalized clip path with size and write-time checks, legacy name migration, and asset reference scanning
use crate::config;
use crate::editor::{audio_imports, media_imports, video_imports};
use crate::locales;
use crate::log;
use crate::shared_values::STATE_LAYOUT_EDIT_DRAFTS_FILE;
use crate::storage::file_util::{self, ClipPath};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const MAX_EDIT_BYTES: usize = 512 * 1024;

fn store_path() -> PathBuf {
    file_util::state_file_path(STATE_LAYOUT_EDIT_DRAFTS_FILE)
}

fn fail(msg: String) -> Value {
    json!({ "ok": false, "message": msg })
}

fn full_clip_path(name_or_path: &Path) -> PathBuf {
    if name_or_path.is_absolute() {
        file_util::full_path(name_or_path)
    } else {
        let name = name_or_path.to_string_lossy();
        file_util::full_path(&file_util::locate_clip(&name, &config::get_clip_dir()))
    }
}

fn key_for(path: &Path) -> String {
    full_clip_path(path).to_string_lossy().to_uppercase()
}

fn matches_entry(entry: Option<&Map<String, Value>>, path: &Path) -> bool {
    let Some(entry) = entry else {
        return false;
    };
    if let Some(src) = entry.get("source").and_then(Value::as_str)
        && key_for(Path::new(src)) != key_for(path)
    {
        return false;
    }
    if !path.is_file() || file_util::is_reparse_point(path) {
        return false;
    }
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if entry.get("size").and_then(Value::as_u64) != Some(meta.len()) {
        return false;
    }
    let written_ft = meta.last_write_time();
    if let Some(ticks) = entry.get("mtimeTicks").and_then(Value::as_i64) {
        ticks == file_util::filetime_to_dotnet_ticks(written_ft)
    } else {
        entry.get("mtime").and_then(Value::as_i64) == Some(file_util::filetime_to_unix_secs(written_ft))
    }
}

fn lookup_entry(db: &mut Map<String, Value>, clip: &ClipPath) -> (Option<Map<String, Value>>, bool) {
    let key = key_for(&clip.full);
    if let Some(scoped) = db.get(&key).and_then(Value::as_object) {
        return (
            if matches_entry(Some(scoped), &clip.full) {
                Some(scoped.clone())
            } else {
                None
            },
            false,
        );
    }
    let Some(legacy) = db.get(&clip.name).and_then(Value::as_object) else {
        return (None, false);
    };
    if !matches_entry(Some(legacy), &clip.full) {
        return (None, false);
    }
    let mut entry = legacy.clone();
    entry.insert("source".into(), json!(clip.full.to_string_lossy().to_string()));
    if let Ok(meta) = fs::metadata(&clip.full) {
        entry.insert(
            "mtimeTicks".into(),
            json!(file_util::filetime_to_dotnet_ticks(meta.last_write_time())),
        );
    }
    db.insert(key, Value::Object(entry.clone()));
    db.remove(&clip.name);
    (Some(entry), true)
}

pub fn list() -> Value {
    let mut rows: Vec<(i64, Value)> = Vec::new();
    let mut seen = HashSet::new();
    let folder = file_util::full_path(&config::get_clip_dir());
    let _ = file_util::clip_store_update(&store_path(), 0, |db| {
        let mut changed = false;
        let prop_names: Vec<String> = db.keys().cloned().collect();
        for prop_name in prop_names {
            let Some(saved) = db.get(&prop_name).and_then(Value::as_object).cloned() else {
                continue;
            };
            if let Some(src_val) = saved.get("source")
                && !src_val.is_null()
                && !src_val.is_string()
            {
                continue;
            }
            let source = saved.get("source").and_then(Value::as_str);
            let name = match source {
                Some(s) => Path::new(s)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string(),
                None => prop_name.clone(),
            };
            let Some(clip) = file_util::resolve_safe_clip_path(&name, None) else {
                continue;
            };
            let parent = clip.full.parent().unwrap_or_else(|| Path::new(""));
            if !file_util::library_root(parent)
                .to_string_lossy()
                .eq_ignore_ascii_case(&folder.to_string_lossy())
            {
                continue;
            }
            if let Some(s) = source
                && key_for(Path::new(s)) != key_for(&clip.full)
            {
                continue;
            }
            if !seen.insert(clip.name.to_ascii_lowercase()) {
                continue;
            }
            let (entry, migrated) = lookup_entry(db, &clip);
            changed |= migrated;
            let Some(entry) = entry else { continue };
            let saved_at = entry.get("savedAt").and_then(Value::as_i64).unwrap_or(0);
            let duration = entry.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
            rows.push((
                saved_at,
                json!({
                    "name": clip.name,
                    "savedAt": saved_at,
                    "duration": duration,
                }),
            ));
        }
        Ok(changed)
    })
    .map_err(|e| log::write(&format!("EditDrafts.List: {e}")));

    rows.sort_by_key(|a| std::cmp::Reverse(a.0));
    let drafts: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
    json!({ "ok": true, "drafts": drafts })
}

pub fn get(name: &str) -> (u16, Value) {
    let Some(clip) = file_util::resolve_safe_clip_path(name, None) else {
        return (400, fail(locales::message("common.badFilename", &[])));
    };
    let mut found: Option<Map<String, Value>> = None;
    if let Err(e) = file_util::clip_store_update(&store_path(), 0, |db| {
        let (entry, migrated) = lookup_entry(db, &clip);
        found = entry;
        Ok(migrated)
    }) {
        log::write(&format!("EditDrafts.Get: {e}"));
        return (500, fail(locales::message("editor.theDraftsCouldNotBeRead", &[])));
    }
    let Some(entry) = found else {
        return (404, fail(locales::message("editor.thereIsNoDraftForThis", &[])));
    };
    let Some(edit) = entry.get("edit").filter(|v| v.is_object()) else {
        return (500, fail(locales::message("editor.theDraftsCouldNotBeRead", &[])));
    };
    (
        200,
        json!({
            "ok": true,
            "name": clip.name,
            "savedAt": entry.get("savedAt").and_then(Value::as_i64).unwrap_or(0),
            "duration": entry.get("duration").and_then(Value::as_f64).unwrap_or(0.0),
            "edit": edit,
        }),
    )
}

pub fn save(name: &str, edit: &Value) -> Value {
    let Some(clip) = file_util::resolve_safe_clip_path(name, None) else {
        return fail(locales::message("common.clipNotFound", &[]));
    };
    if !clip.full.is_file() {
        return fail(locales::message("common.clipNotFound", &[]));
    }
    if !edit.is_object() {
        return fail(locales::message("editor.badEdit", &[]));
    }
    let serialized = serde_json::to_string(edit).unwrap_or_default();
    if serialized.len() > MAX_EDIT_BYTES {
        return fail(locales::message("editor.theEditIsTooLargeTo", &[]));
    }
    let now = file_util::now_unix_secs();
    let duration = edit
        .get("duration")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if !duration.is_finite() || duration < 0.0 {
        return fail(locales::message("editor.invalidDraftDuration", &[]));
    }
    let Ok(meta) = fs::metadata(&clip.full) else {
        return fail(locales::message("common.clipNotFound", &[]));
    };
    let written_ft = meta.last_write_time();
    if let Err(e) = file_util::clip_store_update(&store_path(), 0, |db| {
        let legacy_matches = matches_entry(db.get(&clip.name).and_then(Value::as_object), &clip.full);
        if legacy_matches {
            db.remove(&clip.name);
        }
        db.insert(
            key_for(&clip.full),
            json!({
                "source": clip.full.to_string_lossy().to_string(),
                "savedAt": now,
                "size": meta.len() as i64,
                "mtime": file_util::filetime_to_unix_secs(written_ft),
                "mtimeTicks": file_util::filetime_to_dotnet_ticks(written_ft),
                "duration": duration,
                "edit": edit,
            }),
        );
        Ok(true)
    }) {
        log::write(&format!("EditDrafts.Save: {e}"));
        return fail(locales::message("editor.theDraftCouldNotBeKept", &[]));
    }
    if let Some(imports) = edit.get("imports").and_then(Value::as_array) {
        for imp in imports.iter().take(crate::editor::limits::AUDIO_IMPORTS_MAX) {
            if let Some(id) = imp.get("id").and_then(Value::as_str)
                && audio_imports::is_id(id)
            {
                let _ = audio_imports::path_for(id);
            }
        }
    }
    json!({ "ok": true, "savedAt": now })
}

pub fn delete(name: &str) -> Value {
    let Some(clip) = file_util::resolve_safe_clip_path(name, None) else {
        return fail(locales::message("common.badFilename", &[]));
    };
    if let Err(e) = file_util::clip_store_update(&store_path(), 0, |db| Ok(remove_from_db(db, &clip.full))) {
        log::write(&format!("EditDrafts.Delete: {e}"));
        return fail(locales::message("editor.theDraftCouldNotBeRemoved", &[]));
    }
    json!({ "ok": true })
}

pub fn rename(from: &Path, to: &Path) -> bool {
    let res = file_util::clip_store_update(&store_path(), 0, |db| {
        let source = full_clip_path(from);
        let target = full_clip_path(to);
        let mut key = key_for(&source);
        let mut entry = db.get(&key).and_then(Value::as_object).cloned();
        if entry.is_none()
            && let Some(fname) = source.file_name().and_then(|s| s.to_str())
            && matches_entry(db.get(fname).and_then(Value::as_object), &target)
        {
            key = fname.to_string();
            entry = db.get(&key).and_then(Value::as_object).cloned();
        }
        let Some(orig_entry) = entry else {
            return Ok(false);
        };
        let mut moved = orig_entry.clone();
        moved.insert("source".into(), json!(target.to_string_lossy().to_string()));
        if !matches_entry(Some(&moved), &target) {
            return Ok(false);
        }
        let target_key = key_for(&target);
        if key != target_key && matches_entry(db.get(&target_key).and_then(Value::as_object), &target) {
            return Ok(false);
        }
        if key == target_key && orig_entry == moved {
            return Ok(false);
        }
        if key != target_key {
            db.remove(&key);
        }
        db.insert(target_key, Value::Object(moved));
        Ok(true)
    });
    match res {
        Ok(_) => true,
        Err(e) => {
            log::write(&format!("EditDrafts.Rename: {e}"));
            false
        }
    }
}

pub fn follow(path: &Path, old_size: i64, old_mtime_ticks: i64) {
    let _ = file_util::clip_store_update(&store_path(), 0, |db| {
        let Ok(meta) = fs::metadata(path) else {
            return Ok(false);
        };
        let old_seconds = file_util::dotnet_ticks_to_unix_secs(old_mtime_ticks);
        let written_ft = meta.last_write_time();
        let new_secs = file_util::filetime_to_unix_secs(written_ft);
        let new_ticks = file_util::filetime_to_dotnet_ticks(written_ft);
        let full_key = key_for(path);
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
        let mut changed = false;
        for key in [full_key.clone(), fname] {
            let Some(entry) = db.get_mut(&key).and_then(Value::as_object_mut) else {
                continue;
            };
            if key != full_key && entry.contains_key("source") {
                continue;
            }
            if entry.get("size").and_then(Value::as_i64) != Some(old_size) {
                continue;
            }
            let mtime_ok = if let Some(ticks) = entry.get("mtimeTicks").and_then(Value::as_i64) {
                ticks == old_mtime_ticks
            } else {
                entry.get("mtime").and_then(Value::as_i64) == Some(old_seconds)
            };
            if !mtime_ok {
                continue;
            }
            entry.insert("size".into(), json!(meta.len() as i64));
            entry.insert("mtime".into(), json!(new_secs));
            entry.insert("mtimeTicks".into(), json!(new_ticks));
            changed = true;
        }
        Ok(changed)
    })
    .map_err(|e| log::write(&format!("EditDrafts.Follow: {e}")));
}

pub fn forget(path_or_name: &Path) {
    let full = full_clip_path(path_or_name);
    if let Err(e) = file_util::clip_store_update(&store_path(), 0, |db| Ok(remove_from_db(db, &full))) {
        log::write(&format!("EditDrafts.Forget: {e}"));
    }
}

fn remove_from_db(db: &mut Map<String, Value>, path: &Path) -> bool {
    let mut changed = db.remove(&key_for(path)).is_some();
    if let Some(name) = path.file_name().and_then(|s| s.to_str())
        && matches_entry(db.get(name).and_then(Value::as_object), path)
    {
        changed |= db.remove(name).is_some();
    }
    changed
}

fn scan_referenced_ids(val: &Value, out: &mut HashSet<String>) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                if (k == "id" || k == "ref")
                    && let Some(id) = v.as_str()
                {
                    if audio_imports::is_id(id) {
                        out.insert(
                            file_util::clip_cache_kind_dir("imports")
                                .join(id)
                                .to_string_lossy()
                                .to_ascii_lowercase(),
                        );
                    }
                    if media_imports::is_id(id) {
                        out.insert(
                            file_util::clip_cache_kind_dir("media")
                                .join(id)
                                .to_string_lossy()
                                .to_ascii_lowercase(),
                        );
                    }
                    if video_imports::is_ref(id) {
                        out.insert(
                            video_imports::dir_for(id)
                                .to_string_lossy()
                                .to_ascii_lowercase(),
                        );
                    }
                }
                scan_referenced_ids(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                scan_referenced_ids(item, out);
            }
        }
        _ => {}
    }
}

pub fn referenced_assets() -> Option<HashSet<String>> {
    match file_util::clip_store_read(&store_path(), 0, |db| {
        let mut paths = HashSet::new();
        for (prop_name, val) in db {
            let Some(entry) = val.as_object() else { continue };
            let Some(edit) = entry.get("edit").filter(|v| v.is_object()) else {
                continue;
            };
            if let Some(src_val) = entry.get("source")
                && !src_val.is_null()
                && !src_val.is_string()
            {
                continue;
            }
            let source = match entry.get("source").and_then(Value::as_str) {
                Some(s) => PathBuf::from(s),
                None => match file_util::resolve_safe_clip_path(prop_name, None) {
                    Some(c) => c.full,
                    None => continue,
                },
            };
            if !matches_entry(Some(entry), &source) {
                continue;
            }
            scan_referenced_ids(edit, &mut paths);
        }
        Ok(paths)
    }) {
        Ok(set) => Some(set),
        Err(e) => {
            log::write(&format!("EditDrafts.ReferencedAssets: {e}"));
            None
        }
    }
}
