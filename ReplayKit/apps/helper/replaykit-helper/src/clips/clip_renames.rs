// NTFS 128-bit file identity tracking, link identity updates, and external rename/move metadata reconciliation
use crate::clips::{clip_store, library, util};
use crate::config;
use crate::editor::drafts;
use crate::log;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const FILES_KEY: &str = "@files";
pub const LINK_IDENTITY_KEY: &str = "link_identity";

#[derive(Clone)]
struct Observed {
    size: u64,
    written: i64,
    created: i64,
    id: String,
}

#[derive(Clone)]
struct CachedVersion {
    size: u64,
    written: i64,
    version: String,
}

// a clip whose file attributes stayed put needs no new handle
#[derive(Default)]
struct RenameCache {
    observed: HashMap<String, Observed>,
    versions: HashMap<String, CachedVersion>,
    saved_root: String,
    saved_db: String,
    saved_signature: String,
    saved_files: Option<Map<String, Value>>,
}

fn cache() -> &'static Mutex<RenameCache> {
    static C: OnceLock<Mutex<RenameCache>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(RenameCache::default()))
}

pub fn identity(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || util::is_reparse_point(path) {
        return None;
    }
    let (vol, high, low) = util::get_file_id_128(path)?;
    let created = util::meta_ctime_ticks(&meta) as u64;
    Some(format!("{vol:016x}:{high:016x}{low:016x}:{created:016x}"))
}

pub fn version(path: &Path) -> Option<String> {
    let id = identity(path)?;
    let meta = fs::metadata(path).ok()?;
    let full = util::full_path(path).to_string_lossy().to_uppercase();
    let state_str = format!(
        "{full}\n{id}:{}:{}",
        meta.len(),
        util::meta_mtime_ticks(&meta)
    );
    Some(util::sha256_hex_upper(state_str.as_bytes()))
}

pub fn version_with_meta(path: &Path, len: u64, mtime_ticks: i64) -> Option<String> {
    let full = util::full_path(path).to_string_lossy().to_uppercase();
    {
        let rc = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = rc.versions.get(&full)
            && prev.size == len
            && prev.written == mtime_ticks
        {
            return Some(prev.version.clone());
        }
    }
    let id = identity(path)?;
    let state_str = format!("{full}\n{id}:{len}:{mtime_ticks}");
    let ver = util::sha256_hex_upper(state_str.as_bytes());
    let mut rc = cache().lock().unwrap_or_else(|e| e.into_inner());
    if rc.versions.len() >= 4096 {
        rc.versions.clear();
    }
    rc.versions.insert(
        full,
        CachedVersion {
            size: len,
            written: mtime_ticks,
            version: ver.clone(),
        },
    );
    Some(ver)
}

fn resolve_rel(root: &Path, relative: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = relative.split('\\').collect();
    if parts.is_empty() || parts.len() > 2 {
        return None;
    }
    let last = *parts.last()?;
    if library::get_safe_filename(last).as_deref() != Some(last) {
        return None;
    }
    if parts.len() == 2 && !library::is_game_folder_name(parts[0]) {
        return None;
    }
    Some(root.join(relative))
}

fn prefix_for(root: &Path) -> String {
    let s = root.to_string_lossy();
    if s.ends_with('\\') {
        s.into_owned()
    } else {
        format!("{s}\\")
    }
}

fn scan(root: &Path, files: &[PathBuf], rc: &mut RenameCache) -> Map<String, Value> {
    let prefix = prefix_for(root);
    let prefix_low = prefix.to_ascii_lowercase();
    let mut current = Map::new();
    let mut next = HashMap::new();

    for file in files {
        let Ok(meta) = fs::metadata(file) else {
            continue;
        };
        if !meta.is_file() || util::is_reparse_point(file) || !library::is_library_clip(file) {
            continue;
        }
        let full_str = file.to_string_lossy().to_string();
        if !full_str.to_ascii_lowercase().starts_with(&prefix_low) {
            continue;
        }
        let rel = &full_str[prefix.len()..];
        if resolve_rel(root, rel).is_none() {
            continue;
        }
        let size = meta.len();
        let written = util::meta_mtime_ticks(&meta);
        let created = util::meta_ctime_ticks(&meta);
        let item = match rc.observed.get(&full_str) {
            Some(prev)
                if prev.size == size && prev.written == written && prev.created == created =>
            {
                prev.clone()
            }
            _ => {
                let Some(id) = identity(file) else {
                    continue;
                };
                Observed {
                    size,
                    written,
                    created,
                    id,
                }
            }
        };
        current.insert(rel.to_string(), Value::String(item.id.clone()));
        next.insert(full_str, item);
    }
    rc.observed = next;
    current
}

fn unique_ids(files: &Map<String, Value>) -> HashMap<String, String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for v in files.values() {
        if let Some(s) = v.as_str() {
            *counts.entry(s).or_insert(0) += 1;
        }
    }
    let mut out = HashMap::new();
    for (k, v) in files {
        if let Some(s) = v.as_str()
            && counts.get(s) == Some(&1)
        {
            out.insert(s.to_string(), k.clone());
        }
    }
    out
}

pub fn missing_identities(root: &Path, entries: &Map<String, Value>) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Some(files) = entries.get(FILES_KEY).and_then(Value::as_object) else {
        return ids;
    };
    for (id, rel) in unique_ids(files) {
        if let Some(p) = resolve_rel(root, &rel)
            && !p.exists()
        {
            ids.insert(id);
        }
    }
    ids
}

fn bind_legacy_links(
    db: &mut Map<String, Value>,
    previous: &Map<String, Value>,
    files_on_disk: &Map<String, Value>,
) -> bool {
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    let mut name_val: HashMap<String, String> = HashMap::new();
    for (k, v) in previous {
        if let Some(fname) = Path::new(k).file_name().and_then(|s| s.to_str()) {
            let low = fname.to_ascii_lowercase();
            *name_counts.entry(low.clone()).or_insert(0) += 1;
            if let Some(s) = v.as_str() {
                name_val.insert(low, s.to_string());
            }
        }
    }
    let mut changed = false;
    for (rel, val) in files_on_disk {
        let Some(fname) = Path::new(rel).file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(entry) = db.get_mut(fname).and_then(Value::as_object_mut) else {
            continue;
        };
        if !entry.get("url").is_some_and(Value::is_string) || entry.contains_key(LINK_IDENTITY_KEY)
        {
            continue;
        }
        let prior = previous
            .get(rel)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                let low = fname.to_ascii_lowercase();
                if name_counts.get(&low) == Some(&1) {
                    name_val.get(&low).cloned()
                } else {
                    None
                }
            })
            .or_else(|| val.as_str().map(ToOwned::to_owned));
        if let Some(id) = prior
            && !id.is_empty()
        {
            entry.insert(LINK_IDENTITY_KEY.into(), Value::String(id));
            changed = true;
        }
    }
    changed
}

pub fn follow_link(root: &Path, path: &Path, previous_identity: &str) -> bool {
    if previous_identity.is_empty() {
        return true;
    }
    let full_root = util::full_path(root);
    let full_path = util::full_path(path);
    let prefix = prefix_for(&full_root);
    let path_str = full_path.to_string_lossy();
    if !path_str
        .to_ascii_lowercase()
        .starts_with(&prefix.to_ascii_lowercase())
    {
        return true;
    }
    let Some(current) = identity(&full_path) else {
        return false;
    };
    let Some(name) = full_path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let rel = path_str[prefix.len()..].to_string();
    let res = library::update_library_db(
        |db| {
            let known_from_files = db
                .get(FILES_KEY)
                .and_then(Value::as_object)
                .and_then(|f| f.get(&rel))
                .cloned();
            let Some(entry) = db.get_mut(name).and_then(Value::as_object_mut) else {
                return false;
            };
            if !entry.get("url").is_some_and(Value::is_string) {
                return false;
            }
            let known = entry.get(LINK_IDENTITY_KEY).cloned().or(known_from_files);
            if let Some(kv) = known
                && kv.as_str() != Some(previous_identity)
            {
                return false;
            }
            entry.insert(LINK_IDENTITY_KEY.into(), Value::String(current.clone()));
            true
        },
        &full_root,
    );
    if let Err(e) = res {
        log::write(&format!("Clip link update: {e}"));
        return false;
    }
    true
}

pub fn reconcile(root: &Path, files: &[PathBuf]) -> bool {
    let root_full = util::full_path(root);
    let db_path = config::get_db_path();
    let signature = library::get_clips_db_cache_signature(&root_full);

    let mut rc = cache().lock().unwrap_or_else(|e| e.into_inner());
    let files_on_disk = scan(&root_full, files, &mut rc);
    if rc.saved_root == root_full.to_string_lossy()
        && rc.saved_db == db_path.to_string_lossy()
        && rc.saved_signature == signature
        && db_path.exists()
        && rc.saved_files.as_ref() == Some(&files_on_disk)
    {
        return true;
    }
    drop(rc);

    let entries = match clip_store::read_folder(&db_path, &root_full, |db| Ok(db.clone())) {
        Ok(m) => m,
        Err(e) => {
            log::write(&format!("Clip rename recovery: {e}"));
            return false;
        }
    };
    let previous = entries
        .get(FILES_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let new_ids = unique_ids(&files_on_disk);
    let names: HashSet<String> = files
        .iter()
        .filter(|f| library::is_library_clip(f))
        .filter_map(|f| f.file_name().and_then(|s| s.to_str()))
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let mut moved: HashSet<String> = HashSet::new();

    for (id, prev_rel) in unique_ids(&previous) {
        let Some(new_rel) = new_ids.get(&id) else {
            continue;
        };
        if new_rel == &prev_rel {
            continue;
        }
        let (Some(from), Some(to)) = (resolve_rel(&root_full, &prev_rel), resolve_rel(&root_full, new_rel))
        else {
            continue;
        };
        let ext_from = from.extension().and_then(|s| s.to_str()).unwrap_or("");
        let ext_to = to.extension().and_then(|s| s.to_str()).unwrap_or("");
        if !ext_from.eq_ignore_ascii_case(ext_to) {
            continue;
        }
        let old_name = from.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let new_name = to.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if (!from
            .to_string_lossy()
            .eq_ignore_ascii_case(&to.to_string_lossy())
            && from.exists())
            || (!old_name.eq_ignore_ascii_case(new_name)
                && names.contains(&old_name.to_ascii_lowercase()))
        {
            continue;
        }
        if identity(&to).as_deref() != Some(id.as_str()) {
            continue;
        }
        if !move_metadata(&root_full, &from, &to, Some(&id)) {
            return false;
        }
        moved.insert(prev_rel);
    }

    // keep the identity of a missing clip with metadata so it can be found if its folder is adopted later
    let mut current = files_on_disk.clone();
    for (old_rel, old_val) in &previous {
        if moved.contains(old_rel)
            || current.contains_key(old_rel)
            || resolve_rel(&root_full, old_rel).is_none()
        {
            continue;
        }
        if let Some(fname) = Path::new(old_rel).file_name().and_then(|s| s.to_str())
            && entries.get(fname).is_some_and(Value::is_object)
        {
            current.insert(old_rel.clone(), old_val.clone());
        }
    }

    let update_res = library::update_library_db(
        |db| {
            let changed = bind_legacy_links(db, &previous, &files_on_disk);
            if previous == current {
                return changed;
            }
            db.insert(FILES_KEY.into(), Value::Object(current.clone()));
            true
        },
        &root_full,
    );
    if let Err(e) = update_res {
        log::write(&format!("Clip rename recovery: {e}"));
        return false;
    }

    let mut rc = cache().lock().unwrap_or_else(|e| e.into_inner());
    rc.saved_root = root_full.to_string_lossy().to_string();
    rc.saved_db = db_path.to_string_lossy().to_string();
    rc.saved_signature = library::get_clips_db_cache_signature(&root_full);
    rc.saved_files = Some(files_on_disk);
    true
}

pub fn move_metadata(root: &Path, from: &Path, to: &Path, id: Option<&str>) -> bool {
    let old_name = from
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let new_name = to
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let prefix = prefix_for(root);
    let prefix_low = prefix.to_ascii_lowercase();

    if !drafts::rename(from, to) {
        return false;
    }
    if old_name != new_name {
        library::rename_favorite(root, &old_name, &new_name);
    }

    let from_str = from.to_string_lossy().to_string();
    let to_str = to.to_string_lossy().to_string();
    let id_owned = id.map(ToOwned::to_owned);

    let res = library::update_library_db(
        |db| {
            let mut changed = false;
            if old_name != new_name
                && db.get(&old_name).is_some_and(Value::is_object)
                && let Some(src) = db.remove(&old_name)
            {
                db.insert(new_name.clone(), src);
                changed = true;
            }
            // record the new path in the same write so another rename can follow it immediately
            if let Some(ref fid) = id_owned
                && from_str.to_ascii_lowercase().starts_with(&prefix_low)
                && to_str.to_ascii_lowercase().starts_with(&prefix_low)
            {
                let before = &from_str[prefix.len()..];
                let after = &to_str[prefix.len()..];
                let files_val = db
                    .entry(FILES_KEY.to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(files) = files_val.as_object_mut() {
                    if files.get(before).and_then(Value::as_str) == Some(fid.as_str()) {
                        files.remove(before);
                        changed = true;
                    }
                    if files.get(after).and_then(Value::as_str) != Some(fid.as_str()) {
                        files.insert(after.to_string(), Value::String(fid.clone()));
                        changed = true;
                    }
                }
            }
            changed
        },
        root,
    );
    match res {
        Ok(_) => {
            cache().lock().unwrap_or_else(|e| e.into_inner()).saved_files = None;
            true
        }
        Err(e) => {
            log::write(&format!("Clip rename metadata: {e}"));
            false
        }
    }
}
