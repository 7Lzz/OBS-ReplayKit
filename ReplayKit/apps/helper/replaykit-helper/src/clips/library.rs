// clip listing, the clips db (streamable url + compression history per filename), the ffprobe metadata index, favorites/sort ui state, and filename/path safety checks; index repair runs in clip_index_worker
use crate::clips::{
    clip_audio_tracks, clip_files, clip_filmstrip, clip_index_worker, clip_renames, clip_store,
    deleted_history, media, util, SafeClipPath,
};
use crate::config;
use crate::editor::{drafts, job_coordinator, trim};
use crate::games;
use crate::locales;
use crate::log;
use crate::settings::store as settings_store;
use crate::state::{constants, state};
use crate::upload::upload_state;
use base64::Engine;
use chrono::{Datelike, Local, TimeZone};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

// every clip is filed in a folder of the clip folder named after its game (Unassigned, Desktop and Mixed for the others) and keeps its plain file name as its id; the folders that hold clips are listed in the clips db, so a folder the user made in the clip folder for something else never joins the library
const GAME_FOLDERS_KEY: &str = "@folders";
const LOW_SPACE_BYTES: i64 = 5 * 1024 * 1024 * 1024;

#[derive(Default)]
struct GameFolderCache {
    sig: String,
    names: Vec<String>,
    // the folders that exist, kept for a moment since every thumbnail and cache key asks
    dirs_sig: String,
    dirs_at: Option<Instant>,
    dirs: Vec<PathBuf>,
}

fn game_folder_gate() -> &'static Mutex<GameFolderCache> {
    static G: OnceLock<Mutex<GameFolderCache>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(GameFolderCache::default()))
}

fn collapse_ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

pub fn get_safe_filename(raw: &str) -> Option<String> {
    if raw.is_empty() || util::has_invalid_filename_char(raw) {
        return None;
    }
    let name = Path::new(raw).file_name()?.to_str()?.trim();
    // windows holds no file name longer than this, and a longer one would fail deep in path handling instead of here
    if name.is_empty() || name.len() > 255 {
        return None;
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))?;
    if !constants::is_allowed_ext(&ext) {
        return None;
    }
    let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if stem.is_empty() || replaykit_shared::win32_common::is_windows_reserved_stem(stem) {
        return None;
    }
    Some(name.to_string())
}

pub fn get_safe_clip_path_in(raw: &str, folder: &Path) -> Option<SafeClipPath> {
    let name = get_safe_filename(raw)?;
    let root = util::full_path(folder);
    let located = locate_clip(&name, Some(&root));
    let full = util::full_path(&located);
    // a name that makes the path longer than windows allows names no clip of the folder
    if full.to_string_lossy().len() >= 260 {
        return None;
    }
    let root_s = root.to_string_lossy();
    let prefix = if root_s.ends_with('\\') {
        root_s.to_string()
    } else {
        format!("{root_s}\\")
    };
    let full_s = full.to_string_lossy();
    if !full_s
        .to_ascii_lowercase()
        .starts_with(&prefix.to_ascii_lowercase())
    {
        return None;
    }
    if full.exists() && util::is_reparse_point(&full) {
        return None;
    }
    let rel = full_s[prefix.len()..].to_string();
    Some(SafeClipPath { name, full, rel })
}

pub fn resolve_safe_clip_path(raw: &str) -> Option<SafeClipPath> {
    get_safe_clip_path_in(raw, &config::get_clip_dir())
}

// what the editor reads a clip by: a clip of the folder, or a video picked from outside it; only routes that read go through this, never the ones that delete or rename
pub fn get_editor_source(raw: &str) -> Option<SafeClipPath> {
    if crate::editor::video_imports::is_ref(raw) {
        return crate::editor::video_imports::resolve(raw).map(|c| SafeClipPath {
            name: c.name.clone(),
            full: c.full,
            rel: c.name,
        });
    }
    resolve_safe_clip_path(raw)
}

pub fn is_game_folder_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 80
        || name.trim() != name
        || name.ends_with('.')
        || util::has_invalid_filename_char(name)
        || name.contains('%')
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "screenshots" | "con" | "prn" | "aux" | "nul") {
        return false;
    }
    if lower.len() == 4
        && (lower.starts_with("com") || lower.starts_with("lpt"))
        && matches!(lower.as_bytes()[3], b'1'..=b'9')
    {
        return false;
    }
    true
}

// the folder name a game gets, the same one the plugin names the saved file after; empty when the name cannot be a folder
pub fn game_folder_for(game: &str) -> String {
    if game.is_empty() || game.len() > 160 || game.chars().any(|c| c.is_control()) {
        return String::new();
    }
    let cleaned: String = game
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '%') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let collapsed = collapse_ws_re().replace_all(cleaned.trim(), " ");
    let mut name: String = collapsed.chars().take(80).collect();
    while name.ends_with('.') || name.ends_with(' ') {
        name.pop();
    }
    if is_game_folder_name(&name) {
        name
    } else {
        String::new()
    }
}

fn game_folder_names(root: &Path) -> Vec<String> {
    let db = config::get_db_path();
    let sig = match fs::metadata(&db) {
        Ok(m) => format!(
            "{}|{}:{}",
            root.to_string_lossy().to_uppercase(),
            m.len(),
            util::meta_mtime_ticks(&m)
        ),
        Err(_) => format!("{}|missing", root.to_string_lossy().to_uppercase()),
    };
    {
        let g = game_folder_gate().lock().unwrap_or_else(|e| e.into_inner());
        if g.sig == sig {
            return g.names.clone();
        }
    }
    let names = clip_store::read_folder(&db, root, |data| {
        let mut out: Vec<String> = data
            .get(GAME_FOLDERS_KEY)
            .and_then(Value::as_object)
            .map(|o| {
                o.keys()
                    .filter(|n| is_game_folder_name(n))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|a| a.to_ascii_lowercase());
        Ok(out)
    })
    .unwrap_or_default();
    let mut g = game_folder_gate().lock().unwrap_or_else(|e| e.into_inner());
    g.sig = sig;
    g.names = names.clone();
    names
}

// the game folders of a clip folder that exist right now, in name order
pub fn game_folders(root: Option<&Path>) -> Vec<PathBuf> {
    let raw = root
        .map(PathBuf::from)
        .unwrap_or_else(config::get_clip_dir);
    let full = util::full_path(&raw);
    let root_clean = PathBuf::from(util::trim_trailing_sep(&full.to_string_lossy()));
    let names = game_folder_names(&root_clean);
    let key = format!(
        "{}|{}",
        root_clean.to_string_lossy().to_uppercase(),
        names.join("|")
    );
    let now = Instant::now();
    {
        let g = game_folder_gate().lock().unwrap_or_else(|e| e.into_inner());
        if g.dirs_sig == key
            && g.dirs_at
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(2))
        {
            return g.dirs.clone();
        }
    }
    let mut folders = Vec::new();
    for name in names {
        let dir = root_clean.join(&name);
        if dir.is_dir() && !util::is_reparse_point(&dir) {
            folders.push(dir);
        }
    }
    let mut g = game_folder_gate().lock().unwrap_or_else(|e| e.into_inner());
    g.dirs_sig = key;
    g.dirs_at = Some(now);
    g.dirs = folders.clone();
    folders
}

// forgets the folders that were seen, after a move made or emptied one
pub fn forget_folder_cache() {
    let mut g = game_folder_gate().lock().unwrap_or_else(|e| e.into_inner());
    g.dirs_sig.clear();
}

pub fn is_game_folder(dir: &Path) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    let full = util::full_path(dir);
    let full_lossy = full.to_string_lossy();
    let trimmed = util::trim_trailing_sep(&full_lossy);
    game_folders(None).iter().any(|d| {
        util::trim_trailing_sep(&d.to_string_lossy()).eq_ignore_ascii_case(trimmed)
    })
}

// the folder whose clips db scope and screenshots folder a clip folder or game folder uses
pub fn library_root(dir: &Path) -> PathBuf {
    if is_game_folder(dir) {
        let full = util::full_path(dir);
        let trimmed = PathBuf::from(util::trim_trailing_sep(&full.to_string_lossy()));
        trimmed.parent().map(PathBuf::from).unwrap_or(trimmed)
    } else {
        dir.to_path_buf()
    }
}

// what the caches know a clip by: its name in the clip folder, so a clip filed into another folder keeps its thumbnail, filmstrip, peaks and keyframes; a file outside the library is known by its own path
pub fn cache_identity(full: &Path) -> PathBuf {
    let Some(dir) = full.parent() else {
        return full.to_path_buf();
    };
    let Some(fname) = full.file_name() else {
        return full.to_path_buf();
    };
    library_root(dir).join(fname)
}

// the plugin names a saved clip after the folder it saves it in; obs writes both with underscores for spaces when its file names may hold no spaces
pub fn named_after_folder(file: &str, folder: &str) -> bool {
    if folder.is_empty() {
        return false;
    }
    let low_f = file.to_ascii_lowercase();
    let low_d = folder.to_ascii_lowercase();
    low_f.starts_with(&format!("{low_d} ")) || low_f.starts_with(&format!("{low_d}_"))
}

// a clip replaykit saved into a game folder makes that folder part of the library; only a direct folder of the clip folder whose name starts the file name counts, so a recording format with folders of its own never does
pub fn register_game_folder(file: &Path) {
    let raw_root = util::full_path(&config::get_clip_dir());
    let root = PathBuf::from(util::trim_trailing_sep(&raw_root.to_string_lossy()));
    let full = util::full_path(file);
    let Some(dir) = full.parent() else { return };
    let Some(parent_of_dir) = dir.parent() else { return };
    let Some(dir_name) = dir.file_name().and_then(|s| s.to_str()) else { return };
    let Some(file_name) = full.file_name().and_then(|s| s.to_str()) else { return };
    if !parent_of_dir
        .to_string_lossy()
        .eq_ignore_ascii_case(&root.to_string_lossy())
        || !named_after_folder(file_name, dir_name)
    {
        return;
    }
    register_folder(&root, dir_name);
}

pub fn register_folder(root: &Path, name: &str) {
    if !is_game_folder_name(name)
        || game_folder_names(root)
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
    {
        return;
    }
    let name_owned = name.to_string();
    let _ = update_db(
        |db| {
            let folders_val = db
                .entry(GAME_FOLDERS_KEY.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(folders) = folders_val.as_object_mut() else {
                return false;
            };
            if folders
                .keys()
                .any(|k| k.eq_ignore_ascii_case(&name_owned))
            {
                return false;
            }
            folders.insert(name_owned.clone(), Value::Bool(true));
            true
        },
        Some(root),
    );
    forget_folder_cache();
    log::write(&format!("Folder added to the library: {name}"));
}

// a folder that is gone, deleted or renamed in explorer, leaves the list; a renamed one comes back through clip_folder_worker, which finds the clips it knows in it
pub fn prune_folders(root: &Path) {
    let gone: Vec<String> = game_folder_names(root)
        .into_iter()
        .filter(|n| !root.join(n).is_dir())
        .collect();
    if gone.is_empty() {
        return;
    }
    let _ = update_db(
        |db| {
            let Some(folders) = db.get_mut(GAME_FOLDERS_KEY).and_then(Value::as_object_mut) else {
                return false;
            };
            let mut changed = false;
            for name in &gone {
                changed |= folders.remove(name).is_some();
            }
            changed
        },
        Some(root),
    );
    forget_folder_cache();
    log::write(&format!("Folders left the library: {}", gone.join(", ")));
}

// the file a clip name stands for: the clip folder itself first, then its game folders; a name found in none of them is placed in the clip folder
pub fn locate_clip(name: &str, root: Option<&Path>) -> PathBuf {
    let base = root
        .map(PathBuf::from)
        .unwrap_or_else(config::get_clip_dir);
    let direct = base.join(name);
    if direct.is_file() || is_game_folder(&base) {
        return direct;
    }
    for dir in game_folders(Some(&base)) {
        let cand = dir.join(name);
        if cand.is_file() {
            return cand;
        }
    }
    direct
}

pub fn name_taken(name: &str, root: Option<&Path>) -> bool {
    locate_clip(name, root).is_file()
}

// the files of the clip folder and its game folders; a name already seen in the clip folder or an earlier game folder hides a later one, so every name stands for one file
pub fn library_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Ok(entries) = fs::read_dir(root) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file()
                && let Some(fname) = p.file_name().and_then(|s| s.to_str())
                && seen.insert(fname.to_ascii_lowercase())
            {
                files.push(p);
            }
        }
    }
    for dir in game_folders(Some(root)) {
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file()
                    && let Some(fname) = p.file_name().and_then(|s| s.to_str())
                    && seen.insert(fname.to_ascii_lowercase())
                {
                    files.push(p);
                }
            }
        }
    }
    files
}

pub fn is_library_clip(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    if !constants::is_allowed_ext(&ext) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let low = name.to_ascii_lowercase();
    !low.starts_with("_replaykit_")
        && !low.starts_with("_compress_tmp_")
        && !low.starts_with("_trim_tmp_")
}

pub struct DeleteResult {
    // the http status the delete route answers with: 200 deleted, 404 not there, 409 another operation holds the clip, 500 the delete failed
    pub status: u16,
    pub name: String,
    // the clip went into deleted history rather than being deleted for good
    pub kept: bool,
    pub message: String,
    pub warning: String,
}

// deletes one clip, either moving it into deleted history or removing it for good when keep is false, so the storage card and permanent-delete actions share the same path and job checks
pub fn delete_clip(raw_name: &str, keep: bool) -> DeleteResult {
    let selected = resolve_safe_clip_path(raw_name);
    delete_clip_selected(selected.as_ref(), keep)
}

// keep false is for the deletes whose point is the space they free, which a clip kept in deleted history would not give back
pub fn delete_clip_selected(selected: Option<&SafeClipPath>, keep: bool) -> DeleteResult {
    let Some(selected) = selected else {
        return DeleteResult {
            status: 404,
            name: String::new(),
            kept: false,
            message: locales::message("common.clipNotFound", &[]),
            warning: String::new(),
        };
    };
    if !selected.full.is_file() {
        return DeleteResult {
            status: 404,
            name: selected.name.clone(),
            kept: false,
            message: locales::message("common.clipNotFound", &[]),
            warning: String::new(),
        };
    }
    let root = library_root(selected.full.parent().unwrap_or_else(|| Path::new("")));
    let req_id = upload_state::new_request_id();
    let _reservation = match job_coordinator::try_reserve(
        &req_id,
        &selected.name,
        &selected.full,
        "delete",
        None,
        None,
    ) {
        Ok(r) => r,
        Err(busy) => {
            return DeleteResult {
                status: 409,
                name: selected.name.clone(),
                kept: false,
                message: busy,
                warning: String::new(),
            };
        }
    };

    let mut kept = false;
    let mut io_err: Option<io::Error> = None;
    let commit_res = job_coordinator::commit(&req_id, || {
        let inner = (|| -> io::Result<()> {
            let dir = selected.full.parent().unwrap_or_else(|| Path::new(""));
            let safe = get_safe_clip_path_in(&selected.name, dir);
            if safe.is_none()
                || !safe
                    .unwrap()
                    .full
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&selected.full.to_string_lossy())
                || !selected.full.is_file()
            {
                return Err(io::Error::other(locales::message(
                    "common.theSelectedClipChangedReviewThe",
                    &[],
                )));
            }
            // its row of the clips db goes with it, so a restore gets back its link, game and compression marker
            let record = if keep {
                clip_store::read_folder(&config::get_db_path(), &root, |db| {
                    Ok(db.get(&selected.name).and_then(Value::as_object).cloned())
                })
                .ok()
                .flatten()
            } else {
                None
            };
            kept = keep && deleted_history::keep(&selected.full, "clip", &root, record)?;
            if !kept {
                clip_files::delete_when_free(&selected.full)?;
            }
            Ok(())
        })();
        if let Err(e) = inner {
            let msg = e.to_string();
            io_err = Some(e);
            return Err(msg);
        }
        Ok(())
    });

    if let Err(msg) = commit_res {
        if let Some(ref e) = io_err
            && util::is_in_use_io_error(e)
        {
            return DeleteResult {
                status: 409,
                name: selected.name.clone(),
                kept: false,
                message: clip_files::in_use_message(),
                warning: String::new(),
            };
        }
        return DeleteResult {
            status: 500,
            name: selected.name.clone(),
            kept: false,
            message: msg,
            warning: String::new(),
        };
    }

    let mut warning = String::new();
    if let Err(e) = update_library_db(|db| db.remove(&selected.name).is_some(), &root) {
        log::write(&format!("Clip deletion metadata: {e}"));
        invalidate_cache();
        warning = locales::message("common.libraryMetadataNotSaved", &[]);
    }
    // a clip kept in the deleted history can come back at the same path, size and time, where its draft matches it again; deleted history drops the draft once the clip is gone for good
    if !kept {
        drafts::forget(&selected.full);
    }
    DeleteResult {
        status: 200,
        name: selected.name.clone(),
        kept,
        message: String::new(),
        warning,
    }
}

// clips db (filename -> {url, uploaded_at, ...}) with retention expiry
pub fn get_clips_db_cache_signature(folder: &Path) -> String {
    let minute = util::now_unix_secs() / 60;
    let p = config::get_db_path();
    let file_part = match fs::metadata(&p) {
        Ok(m) => format!(
            "{}:{}:{}",
            p.to_string_lossy(),
            m.len(),
            util::meta_mtime_ticks(&m)
        ),
        Err(_) => format!("{}:missing", p.to_string_lossy()),
    };
    format!(
        "folder:{}|minute:{minute}|{file_part}",
        folder.to_string_lossy().to_uppercase()
    )
}

pub fn read_clips_db() -> Map<String, Value> {
    read_clips_db_in(None)
}

pub fn read_clips_db_in(folder: Option<&Path>) -> Map<String, Value> {
    let dir = folder
        .map(PathBuf::from)
        .unwrap_or_else(config::get_clip_dir);
    let sig = get_clips_db_cache_signature(&dir);
    {
        let cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = cm.clips_db_cache
            && cm.clips_db_cache_sig == sig
        {
            return cached.clone();
        }
    }

    let now = util::now_unix_secs();
    let path = config::get_db_path();
    let mut db = Map::new();
    match clip_store::read_folder(&path, &dir, |data| Ok(data.clone())) {
        Ok(parsed) => {
            for (name, val) in parsed {
                let Some(v) = val.as_object() else { continue };
                // compress-history cache is independent of streamable upload state -- a clip might be marked as compressed without ever having been uploaded; read those fields first so they survive even when there is no url entry
                let cmp_entry: Option<Map<String, Value>> = v.get("cmp_mode").and_then(Value::as_str).map(|mode| {
                    let mut m = Map::new();
                    m.insert("cmp_mode".into(), Value::String(mode.to_string()));
                    m.insert("cmp_mtime".into(), json!(v.get("cmp_mtime").and_then(Value::as_i64).unwrap_or(0)));
                    m.insert("cmp_ts".into(), json!(v.get("cmp_ts").and_then(Value::as_i64).unwrap_or(0)));
                    m.insert("cmp_pre".into(), json!(v.get("cmp_pre").and_then(Value::as_i64).unwrap_or(0)));
                    // cmp_ver = 2 marks entries written by the current compression pipeline
                    m.insert("cmp_ver".into(), json!(v.get("cmp_ver").and_then(Value::as_i64).unwrap_or(0)));
                    m
                });

                if let (Some(url), Some(uploaded_at)) = (
                    v.get("url").and_then(Value::as_str),
                    v.get("uploaded_at").and_then(Value::as_i64),
                ) {
                    let ret_sec = v
                        .get("retention_days")
                        .and_then(Value::as_i64)
                        .map(|d| d * 86_400)
                        .unwrap_or(constants::ANON_RETENTION_DAYS as i64 * 86_400);
                    if (now - uploaded_at) < ret_sec {
                        let mut entry = Map::new();
                        entry.insert("url".into(), Value::String(url.to_string()));
                        entry.insert("uploaded_at".into(), json!(uploaded_at));
                        // preserve transcode-state fields the background poller writes; without this they would be dropped on read and the dock would never show the processing badge
                        for key in [
                            "retention_days",
                            "shortcode",
                            "ready",
                            "transcode_status",
                            "transcode_percent",
                            "failed",
                        ] {
                            if let Some(fv) = v.get(key)
                                && !fv.is_null()
                            {
                                entry.insert(key.into(), fv.clone());
                            }
                        }
                        if let Some(lid) = v.get(clip_renames::LINK_IDENTITY_KEY).and_then(Value::as_str) {
                            entry.insert(
                                clip_renames::LINK_IDENTITY_KEY.into(),
                                Value::String(lid.to_string()),
                            );
                        }
                        if let Some(ref cm) = cmp_entry {
                            for (ck, cv) in cm {
                                entry.insert(ck.clone(), cv.clone());
                            }
                        }
                        db.insert(name.clone(), Value::Object(entry));
                    } else if let Some(cm) = cmp_entry {
                        db.insert(name.clone(), Value::Object(cm));
                    }
                } else if let Some(cm) = cmp_entry {
                    // compress-only entry: clip has never been uploaded but its compress history is known
                    db.insert(name.clone(), Value::Object(cm));
                }

                if let Some(cap) = v.get("capture").and_then(Value::as_object) {
                    let entry_val = db
                        .entry(name)
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(obj) = entry_val.as_object_mut() {
                        obj.insert("capture".into(), Value::Object(cap.clone()));
                    }
                }
            }
        }
        Err(e) => log::write(&format!("Read-ClipsDb error: {e}")),
    }

    let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
    cm.clips_db_cache = Some(db.clone());
    cm.clips_db_cache_sig = sig;
    db
}

pub fn write_clips_db(db: &Map<String, Value>) {
    let root = library_root(&config::get_clip_dir());
    let cloned = db.clone();
    let _ = update_library_db(
        |target| {
            *target = cloned.clone();
            true
        },
        &root,
    );
}

pub fn update_db(change: impl FnOnce(&mut Map<String, Value>) -> bool, folder: Option<&Path>) -> io::Result<bool> {
    let dir = folder
        .map(PathBuf::from)
        .unwrap_or_else(config::get_clip_dir);
    let root = library_root(&dir);
    update_library_db(change, &root)
}

pub fn update_library_db(
    change: impl FnOnce(&mut Map<String, Value>) -> bool,
    root: &Path,
) -> io::Result<bool> {
    let result = clip_store::update_folder(&config::get_db_path(), root, |db| Ok(change(db)))?;
    {
        let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
        cm.clips_db_cache = None;
        cm.clips_db_cache_sig.clear();
    }
    invalidate_cache();
    Ok(result)
}

// the transcode fields are optional so an upload records its url and the initial still-processing state in one write, keeping the cmp_* fields
#[allow(clippy::too_many_arguments)]
pub fn mark_uploaded(
    root: &Path,
    name: &str,
    url: &str,
    file_identity: &str,
    shortcode: Option<&str>,
    ready: Option<bool>,
    transcode_status: Option<i32>,
    transcode_percent: Option<i32>,
    retention_days: Option<i32>,
) {
    let _ = update_library_db(
        |db| {
            let mut entry = Map::new();
            entry.insert("url".into(), Value::String(url.to_string()));
            entry.insert(
                clip_renames::LINK_IDENTITY_KEY.into(),
                Value::String(file_identity.to_string()),
            );
            entry.insert("uploaded_at".into(), json!(util::now_unix_secs()));
            entry.insert(
                "retention_days".into(),
                json!(retention_days.unwrap_or_else(constants::get_effective_retention_days)),
            );
            if let Some(sc) = shortcode {
                entry.insert("shortcode".into(), Value::String(sc.to_string()));
            }
            if let Some(r) = ready {
                entry.insert("ready".into(), Value::Bool(r));
            }
            if let Some(ts) = transcode_status {
                entry.insert("transcode_status".into(), json!(ts));
            }
            if let Some(tp) = transcode_percent {
                entry.insert("transcode_percent".into(), json!(tp));
            }
            if let Some(prev) = db.get(name).and_then(Value::as_object) {
                for key in [
                    "capture",
                    "cmp_mode",
                    "cmp_mtime",
                    "cmp_ts",
                    "cmp_pre",
                    "cmp_ver",
                    "filed",
                ] {
                    if let Some(v) = prev.get(key) {
                        entry.insert(key.into(), v.clone());
                    }
                }
            }
            db.insert(name.to_string(), Value::Object(entry));
            true
        },
        root,
    );
}

// called once the compress-overwrite encode + atomic replace succeeds; stores the new mode and freshly-written file mtime as the cache key, plus the timestamp and pre-compress size, so later /clips polls do not re-probe the file
pub fn mark_compressed(
    root: &Path,
    name: &str,
    mode: &str,
    mtime_ticks: i64,
    pre_bytes: u64,
    source_path: &Path,
) {
    if name.trim().is_empty() || (mode != "fast" && mode != "slow") {
        return;
    }
    let created_ticks = fs::metadata(source_path)
        .map(|m| util::meta_ctime_ticks(&m))
        .unwrap_or(0);
    let _ = update_library_db(
        |db| {
            let mut entry = db
                .get(name)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            entry.insert("cmp_mode".into(), Value::String(mode.to_string()));
            entry.insert("cmp_mtime".into(), json!(mtime_ticks));
            entry.insert("cmp_ts".into(), json!(util::now_unix_ms()));
            entry.insert("cmp_pre".into(), json!(pre_bytes));
            // cmp_ver = 2 marks entries written by the dynamic encoder / size-guarded compress pipeline; a cache hit is refused without this field
            entry.insert("cmp_ver".into(), json!(2));
            if let Some(cap) = entry.get_mut("capture").and_then(Value::as_object_mut) {
                if games::prior_identity(Some(cap), pre_bytes, mtime_ticks, created_ticks) {
                    games::stamp(cap, source_path);
                } else {
                    entry.remove("capture");
                }
            }
            db.insert(name.to_string(), Value::Object(entry));
            true
        },
        root,
    );
}

// a clip replaced by a fresh encode of an edit is no longer the compressed file, though its restored mtime would still match the cached marker
pub fn clear_compressed(name: &str, source_path: &Path) {
    if name.trim().is_empty() {
        return;
    }
    let dir = source_path.parent();
    let _ = update_db(
        |db| {
            let Some(entry) = db.get_mut(name).and_then(Value::as_object_mut) else {
                return false;
            };
            let mut changed = false;
            for k in ["cmp_mode", "cmp_mtime", "cmp_ts", "cmp_pre", "cmp_ver"] {
                changed |= entry.remove(k).is_some();
            }
            if entry.is_empty() {
                db.remove(name);
            }
            changed
        },
        dir,
    );
}

pub fn get_link(name: &str, folder: &Path) -> Option<String> {
    let root = library_root(folder);
    clip_store::read_folder(&config::get_db_path(), &root, |db| {
        Ok(db
            .get(name)
            .and_then(|v| v.get("url"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned))
    })
    .ok()
    .flatten()
}

// keep the other metadata of the clip and leave a replacement link intact
pub fn remove_link(name: &str, expected_url: Option<&str>, folder: Option<&Path>) -> bool {
    if name.trim().is_empty() {
        return false;
    }
    update_db(
        |db| {
            let Some(entry) = db.get_mut(name).and_then(Value::as_object_mut) else {
                return false;
            };
            if let Some(exp) = expected_url
                && entry.get("url").and_then(Value::as_str) != Some(exp)
            {
                return false;
            }
            for k in [
                "url",
                "uploaded_at",
                "retention_days",
                "shortcode",
                clip_renames::LINK_IDENTITY_KEY,
                "ready",
                "transcode_status",
                "transcode_percent",
                "failed",
                "transcode_error",
            ] {
                entry.remove(k);
            }
            if entry.is_empty() {
                db.remove(name);
            }
            true
        },
        folder,
    )
    .unwrap_or(false)
}

// copy a clip file to "<name> (copy).<ext>" (or " (copy 2)", " (copy 3)" ...) in the same folder, keeping the source mtime so it sorts right next to the original; the copy starts fresh with no clips_db entry carried over
pub fn duplicate_clip(src: &SafeClipPath) -> Value {
    if !src.full.is_file() {
        return json!({ "ok": false, "message": locales::message("common.clipNotFound", &[]) });
    }
    let dir = src.full.parent().unwrap_or_else(|| Path::new("."));
    let stem = src
        .full
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let ext = src
        .full
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    let mut dest_name = format!("{stem} (copy){ext}");
    let mut dest = dir.join(&dest_name);
    let mut i = 2;
    while dest.exists() || name_taken(&dest_name, None) {
        dest_name = format!("{stem} (copy {i}){ext}");
        dest = dir.join(&dest_name);
        i += 1;
    }
    if dest.to_string_lossy().len() >= 260 {
        return json!({ "ok": false, "message": locales::message("clips.thatNameIsTooLong2", &[]) });
    }
    let req_id = upload_state::new_request_id();
    let _reservation = match job_coordinator::try_reserve(
        &req_id,
        &src.name,
        &src.full,
        "duplicate",
        Some(&dest),
        None,
    ) {
        Ok(r) => r,
        Err(busy) => return json!({ "ok": false, "busy": true, "message": busy }),
    };
    if let Err(msg) = job_coordinator::commit(&req_id, || {
        // create_new avoids silently clobbering a file created concurrently at the same path
        let mut reader = fs::File::open(&src.full).map_err(|e| e.to_string())?;
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|e| e.to_string())?;
        if let Err(e) = std::io::copy(&mut reader, &mut writer) {
            drop(writer);
            let _ = fs::remove_file(&dest);
            return Err(e.to_string());
        }
        Ok(())
    }) {
        return json!({ "ok": false, "message": msg });
    }
    if let Ok(meta) = fs::metadata(&src.full) {
        let _ = util::set_file_times_ticks(&dest, None, Some(util::meta_mtime_ticks(&meta)));
    }
    games::copy_capture(&src.full, &dest);
    invalidate_cache();
    json!({ "ok": true, "name": dest_name })
}

pub fn get_clip_index_signature() -> String {
    let p = config::get_clip_index_path();
    match fs::metadata(&p) {
        Ok(m) => format!(
            "{}:{}:{}",
            p.to_string_lossy(),
            m.len(),
            util::meta_mtime_ticks(&m)
        ),
        Err(_) => format!("{}:missing", p.to_string_lossy()),
    }
}

pub fn read_clip_index() -> Map<String, Value> {
    let sig = get_clip_index_signature();
    {
        let cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = cm.clip_index_cache
            && cm.clip_index_cache_sig == sig
        {
            return cached.clone();
        }
    }
    let path = config::get_clip_index_path();
    let map = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| {
            let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
            serde_json::from_str::<Value>(clean).ok()
        })
        .and_then(|v| v.get("clips")?.as_object().cloned())
        .unwrap_or_default();
    let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
    cm.clip_index_cache = Some(map.clone());
    cm.clip_index_cache_sig = sig;
    map
}

fn last_repair_at() -> &'static Mutex<Option<Instant>> {
    static T: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(None))
}

// claims clip_index_repair_running under the lock before doing any slow work (ffprobe resolution), then runs lock-free so it does not block other metadata lock users
fn start_clip_index_repair_if_needed(
    clip_dir: &Path,
    files: &[(PathBuf, Metadata)],
    index: &Map<String, Value>,
) {
    if !clip_dir
        .to_string_lossy()
        .eq_ignore_ascii_case(&config::get_clip_dir().to_string_lossy())
    {
        return;
    }
    let max_files = if constants::MAX_CLIPS != 0 {
        constants::MAX_CLIPS
    } else {
        20_000
    };
    let claimed = {
        let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
        if cm.clip_index_repair_running {
            return;
        }
        let mut needs = cm.clip_index_repair_queued;
        if !needs {
            let paths: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
            for (p, m) in clip_index_worker::candidates(&paths, max_files) {
                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !clip_index_worker::is_entry_reusable(index.get(fname), &p, &m) {
                    needs = true;
                    break;
                }
            }
        }
        if !needs {
            return;
        }
        let recent = last_repair_at()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|t| t.elapsed() < Duration::from_secs(30));
        if !cm.clip_index_repair_queued && recent {
            return;
        }
        cm.clip_index_repair_running = true;
        cm.clip_index_repair_queued = false;
        *last_repair_at().lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        true
    };
    if !claimed {
        return;
    }

    let Some(ffprobe) = util::resolve_ffprobe() else {
        let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
        cm.clip_index_repair_running = false;
        return;
    };
    let clip_dir_owned = clip_dir.to_path_buf();
    let index_path = config::get_clip_index_path();

    let spawn_res = std::thread::Builder::new()
        .name("clip-index".into())
        .spawn(move || {
            struct RepairGuard;
            impl Drop for RepairGuard {
                fn drop(&mut self) {
                    let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
                    cm.clip_index_repair_running = false;
                    cm.clip_index_cache = None;
                    cm.clip_index_cache_sig.clear();
                }
            }
            let _guard = RepairGuard;
            let fresh = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                clip_index_worker::run(&clip_dir_owned, &index_path, &ffprobe, max_files)
            })) {
                Ok(v) => v,
                Err(_) => {
                    log::write_crash_report("clip_index", "clip index repair worker panicked", false);
                    return;
                }
            };
            drop(_guard);
            invalidate_cache();
            // only the freshest few -- an old backlog does not need proactive warming, and capping this keeps a first-ever big clip folder from firing a burst of ffprobe/shell-thumbnail work all at once
            if clip_dir_owned
                .to_string_lossy()
                .eq_ignore_ascii_case(&config::get_clip_dir().to_string_lossy())
            {
                for name in fresh.into_iter().take(3) {
                    warm_clip_metadata(&name);
                }
            }
        });
    if spawn_res.is_err() {
        let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
        cm.clip_index_repair_running = false;
    }
}

// fires the keyframe scan and grid thumbnail for a clip in the background before the user opens it; both dedupe/cache by the file's own path+size+mtime so this never races a live editor open
fn warm_clip_metadata(name: &str) {
    let Some(source) = resolve_safe_clip_path(name) else {
        return;
    };
    if !source.full.is_file() {
        return;
    }
    let _ = trim::get_clip_keyframe_times(&source.name);
    let thumb_name = source.name.clone();
    let thumb_full = source.full.clone();
    std::thread::spawn(move || {
        let _ = media::get_cached_thumbnail(&thumb_name, &thumb_full);
    });
    // the film strip and the audio tracks of the editor as well, at low priority so a running game does not notice; a clip written a moment ago may still be recording
    if let Ok(meta) = fs::metadata(&source.full) {
        let age_ticks = util::now_dotnet_ticks() - util::meta_mtime_ticks(&meta);
        if age_ticks > 30 * util::TICKS_PER_SECOND {
            let _ = clip_filmstrip::describe(&source.name, true);
            let _ = clip_audio_tracks::describe(&source.name, true);
        }
    }
}

pub fn normalize_clip_sort(sort: &str) -> &'static str {
    match sort.to_ascii_lowercase().as_str() {
        "oldest" => "oldest",
        "shortest" => "shortest",
        "longest" => "longest",
        "smallest" => "smallest",
        "biggest" => "biggest",
        _ => "newest",
    }
}

fn normalize_favorite_name(val: &Value) -> Option<String> {
    let text = match val {
        Value::String(s) => s.trim(),
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    let name = Path::new(text).file_name()?.to_str()?.trim();
    if name.is_empty() || name.len() > 260 || util::has_invalid_filename_char(name) {
        return None;
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))?;
    if constants::is_allowed_ext(&ext) {
        Some(name.to_string())
    } else {
        None
    }
}

fn normalize_favorite_names(val: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let items: Vec<&Value> = match val {
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(other) if !other.is_null() => vec![other],
        _ => return out,
    };
    for v in items {
        if let Some(name) = normalize_favorite_name(v)
            && seen.insert(name.to_ascii_lowercase())
        {
            out.push(name);
            if out.len() >= 10_000 {
                break;
            }
        }
    }
    out
}

pub fn read_clip_ui_state(folder: Option<&Path>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("favorites".into(), Value::Array(Vec::new()));
    out.insert("sort".into(), Value::String("newest".into()));
    let path = config::get_clip_ui_state_path();
    if !path.is_file() {
        return out;
    }
    let dir = folder
        .map(PathBuf::from)
        .unwrap_or_else(config::get_clip_dir);
    match clip_store::read_folder(&path, &dir, |data| Ok(data.clone())) {
        Ok(parsed) => {
            let favs: Vec<Value> = normalize_favorite_names(parsed.get("favorites"))
                .into_iter()
                .map(Value::String)
                .collect();
            let sort = normalize_clip_sort(
                parsed.get("sort").and_then(Value::as_str).unwrap_or(""),
            );
            out.insert("favorites".into(), Value::Array(favs));
            out.insert("sort".into(), Value::String(sort.into()));
        }
        Err(e) => log::write(&format!("Read-ClipUiState error: {e}")),
    }
    out
}

pub fn rename_favorite(folder: &Path, from: &str, to: &str) {
    let path = config::get_clip_ui_state_path();
    if !path.is_file() {
        return;
    }
    let _ = clip_store::update_folder(&path, folder, |st| {
        let mut names = normalize_favorite_names(st.get("favorites"));
        let Some(pos) = names.iter().position(|n| n.eq_ignore_ascii_case(from)) else {
            return Ok(false);
        };
        if names[pos] == to {
            return Ok(false);
        }
        names[pos] = to.to_string();
        let mut seen = HashSet::new();
        let dedup: Vec<Value> = names
            .into_iter()
            .filter(|n| seen.insert(n.to_ascii_lowercase()))
            .map(Value::String)
            .collect();
        st.insert("favorites".into(), Value::Array(dedup));
        Ok(true)
    });
}

fn clip_ui_revision(state_map: &Map<String, Value>) -> String {
    let favs: Vec<Value> = normalize_favorite_names(state_map.get("favorites"))
        .into_iter()
        .map(Value::String)
        .collect();
    let sort = normalize_clip_sort(
        state_map
            .get("sort")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let norm = json!({ "favorites": favs, "sort": sort });
    let digest = Sha256::digest(norm.to_string().as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

pub fn get_clip_ui_state_payload() -> Value {
    settings_store::with_gate(|| {
        let path = config::get_clip_ui_state_path();
        let folder = config::get_clip_dir();
        let exists = path.is_file();
        let st = read_clip_ui_state(Some(&folder));
        let rev = clip_ui_revision(&st);
        json!({
            "ok": true,
            "exists": exists,
            "folderKey": clip_store::folder_key(&folder),
            "revision": rev,
            "state": Value::Object(st),
        })
    })
}

pub fn save_clip_ui_state_from_json(body: &str) -> Result<Value, String> {
    if body.trim().is_empty() {
        return Err(locales::message("clips.clipStateBodyIsRequired", &[]));
    }
    let incoming: Map<String, Value> = match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(m)) => m,
        _ => return Err(locales::message("clips.invalidClipState", &[])),
    };
    let folder_key_req = incoming
        .get("folderKey")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_rev = incoming
        .get("revision")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    settings_store::with_gate(|| {
        let folder = config::get_clip_dir();
        if folder_key_req != clip_store::folder_key(&folder) {
            return Err(locales::message("clips.theClipFolderChangedReloadThe", &[]));
        }
        let favs: Vec<Value> = normalize_favorite_names(incoming.get("favorites"))
            .into_iter()
            .map(Value::String)
            .collect();
        let sort = normalize_clip_sort(
            incoming.get("sort").and_then(Value::as_str).unwrap_or(""),
        );
        let mut safe = Map::new();
        safe.insert("favorites".into(), Value::Array(favs.clone()));
        safe.insert("sort".into(), Value::String(sort.into()));

        let path = config::get_clip_ui_state_path();
        if let Some(p) = path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let mut conflict = false;
        clip_store::update_folder(&path, &folder, |data| {
            if expected_rev != clip_ui_revision(data) {
                conflict = true;
                return Ok(false);
            }
            data.insert("favorites".into(), Value::Array(favs.clone()));
            data.insert("sort".into(), Value::String(sort.into()));
            Ok(true)
        })
        .map_err(|e| e.to_string())?;
        if conflict {
            return Err(locales::message(
                "clips.favoritesChangedInAnotherViewReload",
                &[],
            ));
        }
        let rev = clip_ui_revision(&safe);
        Ok(json!({
            "ok": true,
            "revision": rev,
            "state": Value::Object(safe),
        }))
    })
}

// the numbers the home page shows next to its recent clips row: clip count, total size, this week's per-day counts, and free space on the clips drive; built from the cached snapshot so polling is cheap
pub fn get_home_summary_payload() -> Value {
    let clips = get_clips_list(None);
    let mut bytes = 0i64;
    let now_local = Local::now();
    let today = now_local.date_naive();
    let today_index = today.weekday().num_days_from_monday() as i32;
    let monday = today - chrono::Duration::days(today_index as i64);
    let mut week = [0i32; 7];

    for clip in &clips {
        bytes += clip.get("size").and_then(Value::as_i64).unwrap_or(0);
        let mtime = clip.get("mtime").and_then(Value::as_i64).unwrap_or(0);
        if mtime <= 0 {
            continue;
        }
        if let Some(dt) = Local.timestamp_opt(mtime, 0).single() {
            let offset = (dt.date_naive() - monday).num_days();
            if (0..7).contains(&offset) {
                week[offset as usize] += 1;
            }
        }
    }

    let root = config::get_clip_dir();
    let (free_bytes, drive) = match util::available_free_space(&root) {
        Some((free, drv)) => (free as i64, drv),
        None => (-1, String::new()),
    };
    json!({
        "ok": true,
        "clipCount": clips.len(),
        "clipBytes": bytes,
        "freeBytes": free_bytes,
        "lowSpace": (0..LOW_SPACE_BYTES).contains(&free_bytes),
        "drive": drive,
        "clipDirExists": root.is_dir(),
        "week": week,
        "todayIndex": today_index,
    })
}

fn duration_of(clip: &Value) -> Option<f64> {
    clip.get("duration")
        .and_then(Value::as_f64)
        .filter(|&d| d > 0.0)
}

fn name_lower(clip: &Value) -> String {
    clip.get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn mtime_of(clip: &Value) -> i64 {
    clip.get("mtime").and_then(Value::as_i64).unwrap_or(0)
}

fn size_of(clip: &Value) -> i64 {
    clip.get("size").and_then(Value::as_i64).unwrap_or(0)
}

pub fn sort_clips_for_page(items: &[Value], sort: &str) -> Vec<Value> {
    let mut out = items.to_vec();
    match normalize_clip_sort(sort) {
        "oldest" => out.sort_by(|a, b| {
            mtime_of(a)
                .cmp(&mtime_of(b))
                .then_with(|| name_lower(a).cmp(&name_lower(b)))
        }),
        "smallest" => out.sort_by(|a, b| {
            size_of(a)
                .cmp(&size_of(b))
                .then_with(|| mtime_of(b).cmp(&mtime_of(a)))
                .then_with(|| name_lower(a).cmp(&name_lower(b)))
        }),
        "biggest" => out.sort_by(|a, b| {
            size_of(b)
                .cmp(&size_of(a))
                .then_with(|| mtime_of(b).cmp(&mtime_of(a)))
                .then_with(|| name_lower(a).cmp(&name_lower(b)))
        }),
        "shortest" => out.sort_by(|a, b| {
            let ra = if duration_of(a).is_some() { 0 } else { 1 };
            let rb = if duration_of(b).is_some() { 0 } else { 1 };
            ra.cmp(&rb)
                .then_with(|| {
                    duration_of(a)
                        .unwrap_or(f64::INFINITY)
                        .total_cmp(&duration_of(b).unwrap_or(f64::INFINITY))
                })
                .then_with(|| mtime_of(b).cmp(&mtime_of(a)))
                .then_with(|| name_lower(a).cmp(&name_lower(b)))
        }),
        "longest" => out.sort_by(|a, b| {
            let ra = if duration_of(a).is_some() { 0 } else { 1 };
            let rb = if duration_of(b).is_some() { 0 } else { 1 };
            ra.cmp(&rb)
                .then_with(|| {
                    duration_of(b)
                        .unwrap_or(0.0)
                        .total_cmp(&duration_of(a).unwrap_or(0.0))
                })
                .then_with(|| mtime_of(b).cmp(&mtime_of(a)))
                .then_with(|| name_lower(a).cmp(&name_lower(b)))
        }),
        _ => out.sort_by(|a, b| {
            mtime_of(b)
                .cmp(&mtime_of(a))
                .then_with(|| name_lower(a).cmp(&name_lower(b)))
        }),
    }
    out
}

// clip listing cache signature so unchanged polls do not re-enumerate the folder or re-serialize a large json list
pub fn get_clips_cache_signature(root: &Path) -> String {
    // the folder itself is part of it, so a list read from one folder can never be served for another whose timestamp happens to match
    let mut parts = vec![format!(
        "path:{}",
        root.to_string_lossy().trim().to_ascii_lowercase()
    )];
    match fs::metadata(root) {
        Ok(m) => {
            parts.push(format!("dir:{}", util::meta_mtime_ticks(&m)));
            for folder in game_folders(Some(root)) {
                if let (Some(fname), Ok(fm)) = (
                    folder.file_name().and_then(|s| s.to_str()),
                    fs::metadata(&folder),
                ) {
                    parts.push(format!("{fname}:{}", util::meta_mtime_ticks(&fm)));
                }
            }
        }
        Err(_) => parts.push("dir:missing".into()),
    }
    for p in [config::get_db_path(), config::get_clip_index_path()] {
        match fs::metadata(&p) {
            Ok(m) => parts.push(format!(
                "{}:{}:{}",
                p.to_string_lossy(),
                m.len(),
                util::meta_mtime_ticks(&m)
            )),
            Err(_) => parts.push(format!("{}:missing", p.to_string_lossy())),
        }
    }
    parts.join("|")
}

pub fn get_clips_list_uncached(folder: Option<&Path>) -> Vec<Value> {
    let root = folder
        .map(PathBuf::from)
        .unwrap_or_else(config::get_clip_dir);
    if !root.is_dir() {
        return Vec::new();
    }
    let now = util::now_unix_secs();
    let eligible: Vec<PathBuf> = library_files(&root)
        .into_iter()
        .filter(|f| is_library_clip(f))
        .collect();
    clip_renames::reconcile(&root, &eligible);
    let db = read_clips_db_in(Some(&root));
    let index = read_clip_index();

    let mut with_meta: Vec<(PathBuf, Metadata)> = Vec::with_capacity(eligible.len());
    let mut items: Vec<Value> = Vec::with_capacity(eligible.len());

    for path in eligible {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let mut item = Map::new();
        item.insert("name".into(), Value::String(fname.to_string()));
        item.insert("size".into(), json!(meta.len()));
        item.insert("mtime".into(), json!(util::meta_mtime_unix_secs(&meta)));

        if let Some(idx_entry) = index.get(fname)
            && clip_index_worker::is_entry_current(Some(idx_entry), &path, &meta)
            && let Some(ie) = idx_entry.as_object()
        {
            if let Some(d) = ie.get("duration").and_then(Value::as_f64)
                && d > 0.0
            {
                item.insert("duration".into(), json!(d));
            }
            for f in ["width", "height"] {
                if let Some(v) = ie.get(f).and_then(Value::as_i64)
                    && v > 0
                {
                    item.insert(f.into(), json!(v));
                }
            }
            if let Some(fps) = ie.get("fps").and_then(Value::as_f64)
                && fps > 0.0
            {
                item.insert("fps".into(), json!(fps));
            }
            if let Some(c) = ie.get("codec").and_then(Value::as_str)
                && !c.trim().is_empty()
            {
                item.insert("codec".into(), Value::String(c.to_string()));
            }
            if let Some(t) = ie.get("tag").and_then(Value::as_str)
                && !t.trim().is_empty()
            {
                item.insert("tag".into(), Value::String(t.to_string()));
            }
            item.insert("indexed".into(), Value::Bool(true));
        }

        let file_mtime_ticks = util::meta_mtime_ticks(&meta);
        let entry = db.get(fname).and_then(Value::as_object);
        let capture = entry
            .and_then(|e| e.get("capture"))
            .and_then(Value::as_object);
        item.insert("capture".into(), games::public_summary(capture, &path));

        if let Some(e) = entry {
            let entry_ver = e.get("cmp_ver").and_then(Value::as_i64).unwrap_or(0);
            if e.get("cmp_mtime").and_then(Value::as_i64) == Some(file_mtime_ticks)
                && entry_ver == 2
                && let Some(mode) = e.get("cmp_mode").and_then(Value::as_str)
                && (mode == "fast" || mode == "slow")
            {
                item.insert("cmp_mode".into(), Value::String(mode.to_string()));
                if let Some(ts) = e.get("cmp_ts").and_then(Value::as_i64)
                    && ts > 0
                {
                    item.insert("cmp_ts".into(), json!(ts));
                }
                if let Some(pre) = e.get("cmp_pre").and_then(Value::as_i64)
                    && pre > 0
                {
                    item.insert("cmp_pre".into(), json!(pre));
                }
            }

            if let (Some(url), Some(uploaded_at), Some(link_id)) = (
                e.get("url").and_then(Value::as_str),
                e.get("uploaded_at").and_then(Value::as_i64),
                e.get(clip_renames::LINK_IDENTITY_KEY).and_then(Value::as_str),
            ) && !link_id.is_empty()
                && clip_renames::identity(&path).as_deref() == Some(link_id)
                && (now - uploaded_at) < constants::get_entry_retention_sec(Some(e))
            {
                item.insert("streamable_url".into(), Value::String(url.to_string()));
                item.insert("uploaded_at".into(), json!(uploaded_at));
                item.insert(
                    "retention_days".into(),
                    json!(
                        e.get("retention_days")
                            .and_then(Value::as_i64)
                            .unwrap_or(constants::ANON_RETENTION_DAYS as i64)
                    ),
                );
                for k in ["ready", "transcode_status", "transcode_percent"] {
                    if let Some(v) = e.get(k)
                        && !v.is_null()
                    {
                        item.insert(k.into(), v.clone());
                    }
                }
            }
        }

        items.push(Value::Object(item));
        with_meta.push((path, meta));
    }

    start_clip_index_repair_if_needed(&root, &with_meta, &index);
    let mut sorted = sort_clips_for_page(&items, "newest");
    if constants::MAX_CLIPS != 0 && sorted.len() > constants::MAX_CLIPS {
        sorted.truncate(constants::MAX_CLIPS);
    }
    sorted
}

struct Snapshot {
    body: Vec<Value>,
    json: String,
    signature: String,
    version: String,
    folder: String,
    created: Instant,
    linked: usize,
    sorted: Mutex<HashMap<String, Arc<Vec<Value>>>>,
}

impl Snapshot {
    fn new(body: Vec<Value>, signature: String, folder: String) -> Self {
        let json = serde_json::to_string(&body).unwrap_or_else(|_| "[]".into());
        let version = util::sha1_hex(json.as_bytes());
        let linked = body
            .iter()
            .filter(|c| {
                c.get("streamable_url")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            })
            .count();
        Self {
            body,
            json,
            signature,
            version,
            folder,
            created: Instant::now(),
            linked,
            sorted: Mutex::new(HashMap::new()),
        }
    }

    fn sorted_for(&self, sort: &str) -> Arc<Vec<Value>> {
        let mut g = self.sorted.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = g.get(sort) {
            return Arc::clone(v);
        }
        let s = Arc::new(sort_clips_for_page(&self.body, sort));
        g.insert(sort.to_string(), Arc::clone(&s));
        s
    }
}

#[derive(Default)]
struct CacheSlot {
    cached: Option<Arc<Snapshot>>,
    generation: u64,
}

fn cache_slot() -> &'static Mutex<CacheSlot> {
    static S: OnceLock<Mutex<CacheSlot>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(CacheSlot::default()))
}

fn snapshot_gate() -> &'static Mutex<()> {
    static G: OnceLock<Mutex<()>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(()))
}

pub fn invalidate_cache() {
    let mut s = cache_slot().lock().unwrap_or_else(|e| e.into_inner());
    s.generation = s.generation.wrapping_add(1);
    s.cached = None;
    drop(s);
    crate::http::events::emit("clips");
    crate::http::events::emit("storage");
}

// which clip folder a list was read from, so a page that keeps clips between polls drops all of them (favorites, drafts, counts) when the folder is switched; a hash so the path itself is not handed out
fn folder_id(dir: &Path) -> String {
    let norm = dir
        .to_string_lossy()
        .trim()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    let hex = util::sha1_hex(norm.as_bytes());
    hex.chars().take(12).collect()
}

fn get_snapshot(folder: Option<&Path>) -> Arc<Snapshot> {
    let _rg = snapshot_gate().lock().unwrap_or_else(|e| e.into_inner());
    let dir = folder
        .map(PathBuf::from)
        .unwrap_or_else(config::get_clip_dir);
    let sig = get_clips_cache_signature(&dir);
    let observed = {
        let s = cache_slot().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref snap) = s.cached
            && snap.signature == sig
            && snap.created.elapsed() < Duration::from_millis(constants::CLIPS_CACHE_MAX_AGE_MS)
        {
            return Arc::clone(snap);
        }
        s.generation
    };
    let snap = Arc::new(Snapshot::new(
        get_clips_list_uncached(Some(&dir)),
        sig,
        folder_id(&dir),
    ));
    let mut s = cache_slot().lock().unwrap_or_else(|e| e.into_inner());
    if s.generation == observed {
        s.cached = Some(Arc::clone(&snap));
    }
    snap
}

pub fn get_clips_list(folder: Option<&Path>) -> Vec<Value> {
    get_snapshot(folder).body.clone()
}

pub fn get_clips_list_json() -> String {
    get_snapshot(None).json.clone()
}

fn page_from_snapshot(
    snap: &Snapshot,
    offset: i32,
    limit: i32,
    sort: &str,
    game: &str,
    linked_only: bool,
    indexing: (bool, bool),
) -> String {
    let (idx_running, idx_queued) = indexing;
    let safe_sort = normalize_clip_sort(sort);
    let items_arc = snap.sorted_for(safe_sort);
    let (total, safe_offset, safe_limit, page, linked) = if game == "all" && !linked_only {
        let total = items_arc.len();
        let safe_offset = (offset.max(0) as usize).min(total);
        let safe_limit = if limit > 0 {
            (limit as usize).min(constants::CLIPS_PAGE_LIMIT_MAX)
        } else {
            total.clamp(1, constants::CLIPS_PAGE_LIMIT_MAX)
        };
        let page: Vec<Value> = if total > 0 && safe_offset < total {
            let end = (safe_offset + safe_limit).min(total);
            items_arc[safe_offset..end].to_vec()
        } else {
            Vec::new()
        };
        (total, safe_offset, safe_limit, page, snap.linked)
    } else {
        let filtered: Vec<&Value> = items_arc
            .iter()
            .filter(|c| {
                games::matches_game(c, game)
                    && (!linked_only
                        || c.get("streamable_url")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty()))
            })
            .collect();
        let total = filtered.len();
        let safe_offset = (offset.max(0) as usize).min(total);
        let safe_limit = if limit > 0 {
            (limit as usize).min(constants::CLIPS_PAGE_LIMIT_MAX)
        } else {
            total.clamp(1, constants::CLIPS_PAGE_LIMIT_MAX)
        };
        let page: Vec<Value> = if total > 0 && safe_offset < total {
            let end = (safe_offset + safe_limit).min(total);
            filtered[safe_offset..end].iter().map(|v| (*v).clone()).collect()
        } else {
            Vec::new()
        };
        let linked = filtered
            .iter()
            .filter(|c| {
                c.get("streamable_url")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            })
            .count();
        (total, safe_offset, safe_limit, page, linked)
    };
    let payload = json!({
        "version": format!("{}|sort:{safe_sort}|game:{game}|linked:{linked_only}", snap.version),
        "folder": snap.folder,
        "total": total,
        "linked": linked,
        "offset": safe_offset,
        "limit": safe_limit,
        "sort": safe_sort,
        "indexing": {
            "running": idx_running,
            "queued": idx_queued,
        },
        "clips": page,
    });
    payload.to_string()
}

pub fn get_clips_page_json(
    offset: i32,
    limit: i32,
    sort: &str,
    game: &str,
    linked_only: bool,
) -> String {
    let snap = get_snapshot(None);
    let (idx_running, idx_queued) = {
        let cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
        (cm.clip_index_repair_running, cm.clip_index_repair_queued)
    };
    page_from_snapshot(
        &snap,
        offset,
        limit,
        sort,
        game,
        linked_only,
        (idx_running, idx_queued),
    )
}

pub fn get_clips_by_name_json(names: &[String], sort: &str) -> String {
    let snap = get_snapshot(None);
    let safe_sort = normalize_clip_sort(sort);
    let mut wanted: HashSet<String> = HashSet::new();
    for raw in names {
        if wanted.len() >= 500 {
            break;
        }
        if raw.trim().is_empty() || raw.contains('\\') || raw.contains('/') {
            continue;
        }
        if let Some(name) = get_safe_filename(raw) {
            wanted.insert(name.to_ascii_lowercase());
        }
    }
    let mut items = Vec::new();
    if !wanted.is_empty() {
        for clip in &snap.body {
            if let Some(cname) = clip.get("name").and_then(Value::as_str)
                && wanted.contains(&cname.to_ascii_lowercase())
            {
                items.push(clip.clone());
            }
        }
    }
    let sorted = sort_clips_for_page(&items, safe_sort);
    json!({
        "version": format!("{}|sort:{safe_sort}|names", snap.version),
        "folder": snap.folder,
        "total": sorted.len(),
        "sort": safe_sort,
        "clips": sorted,
    })
    .to_string()
}

pub fn find_latest_clip() -> Option<SafeClipPath> {
    let root = config::get_clip_dir();
    let clips = get_clips_list_uncached(Some(&root));
    let first = clips.first()?;
    let name = first.get("name")?.as_str()?;
    get_safe_clip_path_in(name, &root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_from_snapshot_slices_and_filters_equivalently() {
        let body: Vec<Value> = (0..10)
            .map(|i| {
                json!({
                    "name": format!("clip_{i:02}.mp4"),
                    "mtime": 1000 + i as i64,
                    "size": 100 + i as i64,
                    "streamable_url": if i % 2 == 0 { "https://streamable.com/abc" } else { "" },
                    "game": "desktop",
                    "capture": { "id": "desktop", "name": "Desktop" }
                })
            })
            .collect();
        let snap = Snapshot::new(body, "sig".into(), "folder".into());

        let page1: Value = serde_json::from_str(&page_from_snapshot(
            &snap,
            2,
            3,
            "newest",
            "all",
            false,
            (false, false),
        ))
        .unwrap();
        assert_eq!(page1["total"], 10);
        assert_eq!(page1["linked"], 5);
        assert_eq!(page1["offset"], 2);
        assert_eq!(page1["limit"], 3);
        let names: Vec<&str> = page1["clips"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["clip_07.mp4", "clip_06.mp4", "clip_05.mp4"]);

        let linked_page: Value = serde_json::from_str(&page_from_snapshot(
            &snap,
            1,
            2,
            "oldest",
            "all",
            true,
            (true, false),
        ))
        .unwrap();
        assert_eq!(linked_page["total"], 5);
        assert_eq!(linked_page["linked"], 5);
        assert_eq!(linked_page["indexing"]["running"], true);
        let lnames: Vec<&str> = linked_page["clips"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(lnames, vec!["clip_02.mp4", "clip_04.mp4"]);
    }
}
