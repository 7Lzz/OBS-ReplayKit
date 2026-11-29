// low-level filesystem identity, mutex json store, clip path safety, mp4 box reader, and upload job state helpers
use crate::config;
use crate::locales;
use crate::log;
use crate::shared::state_layout;
use crate::state::{UploadJobRecord, constants, state};
use crate::win32;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;
use windows::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_FLAGS_AND_ATTRIBUTES, FILE_ID_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileIdInfo, GetFileAttributesW, GetFileInformationByHandleEx, OPEN_EXISTING, SetFileTime,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::PCWSTR;

// difference between 1601-01-01 (win32 filetime epoch) and 0001-01-01 (.net ticks epoch) in 100ns ticks
pub const DOTNET_FILETIME_OFFSET: i64 = 504_911_232_000_000_000;
const UNIX_FILETIME_OFFSET_SECS: i64 = 11_644_473_600;
const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
const GAME_FOLDERS_KEY: &str = "@folders";
const FILES_KEY: &str = "@files";
const LINK_IDENTITY_KEY: &str = "link_identity";

pub const CACHE_DONE_MARKER: &str = "done";
const CACHE_BUDGET_BYTES: i64 = 400 * 1024 * 1024;
const CACHE_MAX_IDLE_SECS: u64 = 30 * 86_400;
const CACHE_UNFINISHED_GRACE_SECS: u64 = 600;

#[derive(Clone, Debug)]
pub struct ClipPath {
    pub name: String,
    pub full: PathBuf,
    pub root: PathBuf,
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_dotnet_ticks() -> i64 {
    let unix_100ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_secs() as i64) * 10_000_000 + (d.subsec_nanos() as i64) / 100)
        .unwrap_or(0);
    unix_100ns + 621_355_968_000_000_000
}

pub fn filetime_to_dotnet_ticks(ft: u64) -> i64 {
    (ft as i64).saturating_add(DOTNET_FILETIME_OFFSET)
}

pub fn filetime_to_unix_secs(ft: u64) -> i64 {
    (ft / 10_000_000) as i64 - UNIX_FILETIME_OFFSET_SECS
}

pub fn dotnet_ticks_to_unix_secs(ticks: i64) -> i64 {
    (ticks - 621_355_968_000_000_000) / 10_000_000
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_upper_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02X}")).collect()
}

pub fn is_reparse_point(path: &Path) -> bool {
    let w = win32::to_wide(&path.to_string_lossy());
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    attrs != u32::MAX && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
}

pub fn file_times_utc(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.creation_time(), meta.last_write_time()))
}

pub fn restore_file_times_utc(path: &Path, created_ft: u64, written_ft: u64) -> io::Result<()> {
    let w = win32::to_wide(&path.to_string_lossy());
    let handle = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_WRITE_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))?;
    if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
        return Err(io::Error::other("CreateFileW returned invalid handle"));
    }
    let cft = FILETIME {
        dwLowDateTime: created_ft as u32,
        dwHighDateTime: (created_ft >> 32) as u32,
    };
    let wft = FILETIME {
        dwLowDateTime: written_ft as u32,
        dwHighDateTime: (written_ft >> 32) as u32,
    };
    let res = unsafe { SetFileTime(handle, Some(&cft), None, Some(&wft)) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| io::Error::other(e.to_string()))
}

pub fn touch_path_now(path: &Path) {
    let ft = now_unix_ms().saturating_mul(10_000) + UNIX_FILETIME_OFFSET_SECS * 10_000_000;
    let w = win32::to_wide(&path.to_string_lossy());
    let flags = if path.is_dir() {
        // FILE_FLAG_BACKUP_SEMANTICS required to open a directory handle
        FILE_FLAGS_AND_ATTRIBUTES(0x0200_0000)
    } else {
        FILE_FLAGS_AND_ATTRIBUTES(0)
    };
    if let Ok(handle) = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_WRITE_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    } {
        if handle != INVALID_HANDLE_VALUE && !handle.is_invalid() {
            let wft = FILETIME {
                dwLowDateTime: ft as u32,
                dwHighDateTime: (ft >> 32) as u32,
            };
            unsafe {
                let _ = SetFileTime(handle, None, None, Some(&wft));
                let _ = CloseHandle(handle);
            }
        }
    }
}

// ntfs volume + 128-bit file id + creation ticks matching ClipRenames.Identity
pub fn file_identity(path: &Path) -> Option<String> {
    if !path.is_file() || is_reparse_point(path) {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    let w = win32::to_wide(&path.to_string_lossy());
    let handle = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .ok()?;
    if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
        return None;
    }
    let mut info = FILE_ID_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            &mut info as *mut FILE_ID_INFO as *mut _,
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .is_ok();
    unsafe {
        let _ = CloseHandle(handle);
    }
    if !ok {
        return None;
    }
    let low = u64::from_le_bytes(info.FileId.Identifier[0..8].try_into().ok()?);
    let high = u64::from_le_bytes(info.FileId.Identifier[8..16].try_into().ok()?);
    if low == 0 && high == 0 {
        return None;
    }
    let created_ticks = filetime_to_dotnet_ticks(meta.creation_time());
    Some(format!(
        "{:016x}:{:016x}{:016x}:{:016x}",
        info.VolumeSerialNumber, high, low, created_ticks as u64
    ))
}

// uppercase full path + identity + size + last-write ticks hashed with sha-256 matching ClipRenames.Version
pub fn file_version(path: &Path) -> Option<String> {
    let identity = file_identity(path)?;
    let meta = fs::metadata(path).ok()?;
    let full = full_path(path);
    let written_ticks = filetime_to_dotnet_ticks(meta.last_write_time());
    let state_str = format!(
        "{}\n{}:{}:{}",
        full.to_string_lossy().to_uppercase(),
        identity,
        meta.len(),
        written_ticks
    );
    Some(sha256_upper_hex(state_str.as_bytes()))
}

pub fn full_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_path(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        normalize_path(&cwd.join(path))
    } else {
        path.to_path_buf()
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

pub fn path_root(path: &Path) -> String {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        if bytes.len() >= 3 && (bytes[2] == b'\\' || bytes[2] == b'/') {
            return format!("{}:\\", (bytes[0] as char).to_ascii_uppercase());
        }
        return format!("{}:", (bytes[0] as char).to_ascii_uppercase());
    }
    if s.starts_with(r"\\") {
        let rest = &s[2..];
        let mut parts = rest.split(['\\', '/']).filter(|p| !p.is_empty());
        if let (Some(srv), Some(share)) = (parts.next(), parts.next()) {
            return format!(r"\\{srv}\{share}");
        }
    }
    String::new()
}

pub fn with_clip_store_lock<T, F>(path: &Path, action: F) -> Result<T, String>
where
    F: FnOnce(&Path) -> Result<T, String>,
{
    let full = full_path(path);
    let upper = full.to_string_lossy().to_uppercase();
    let mutex_name = format!(r"Local\ReplayKit.Clips.{}", sha256_upper_hex(upper.as_bytes()));
    let wname = win32::to_wide(&mutex_name);
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wname.as_ptr())) }
        .map_err(|_| locales::message("clips.clipDatabaseIsBusy", &[]))?;
    let wait = unsafe { WaitForSingleObject(handle, 10_000) };
    let held = wait.0 == 0 || wait.0 == 0x0000_0080;
    if !held {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(locales::message("clips.clipDatabaseIsBusy", &[]));
    }
    let res = action(&full);
    unsafe {
        let _ = ReleaseMutex(handle);
        let _ = CloseHandle(handle);
    }
    res
}

fn load_store_json(path: &Path, max_bytes: u64) -> Result<Map<String, Value>, String> {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e.to_string()),
    };
    if max_bytes > 0 {
        let len = f.metadata().map_err(|e| e.to_string())?.len();
        if len > max_bytes {
            return Err(locales::message("clips.theSavedStateFileIsToo", &[]));
        }
    }
    let mut text = String::new();
    f.read_to_string(&mut text).map_err(|e| e.to_string())?;
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    serde_json::from_str::<Value>(clean)
        .map_err(|e| e.to_string())?
        .as_object()
        .cloned()
        .ok_or_else(|| "JSON root is not an object".to_string())
}

fn write_store_json(path: &Path, db: &Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!("{}.{}.tmp", path.to_string_lossy(), Uuid::new_v4().simple()));
    let body = serde_json::to_string_pretty(&Value::Object(db.clone())).map_err(|e| e.to_string())?;
    let res = (|| -> Result<(), String> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_WRITE_THROUGH)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        win32::move_file_replace(&tmp, path).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if tmp.exists() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn clip_store_read<T, F>(path: &Path, max_bytes: u64, read: F) -> Result<T, String>
where
    F: FnOnce(&Map<String, Value>) -> Result<T, String>,
{
    with_clip_store_lock(path, |full| {
        let db = load_store_json(full, max_bytes)?;
        read(&db)
    })
}

pub fn clip_store_update<F>(path: &Path, max_bytes: u64, change: F) -> Result<bool, String>
where
    F: FnOnce(&mut Map<String, Value>) -> Result<bool, String>,
{
    with_clip_store_lock(path, |full| {
        let mut db = load_store_json(full, max_bytes)?;
        if !change(&mut db)? {
            return Ok(false);
        }
        write_store_json(full, &db)?;
        Ok(true)
    })
}

pub fn folder_key(folder: &Path) -> String {
    let s = full_path(folder)
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_uppercase();
    sha256_upper_hex(s.as_bytes())
}

fn ensure_folder_scope<'a>(
    db: &'a mut Map<String, Value>,
    folder: &Path,
) -> Result<(&'a mut Map<String, Value>, bool), String> {
    let key = folder_key(folder);
    let mut created = false;
    if let Some(existing) = db.get("_folders")
        && !existing.is_object()
    {
        return Err(locales::message("clips.invalidClipFolderMetadata", &[]));
    }
    if !db.contains_key("_folders") {
        let legacy = Value::Object(db.clone());
        let mut folders = Map::new();
        folders.insert(key.clone(), legacy);
        db.insert("_folders".into(), Value::Object(folders));
        created = true;
    }
    let folders = db
        .get_mut("_folders")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| locales::message("clips.invalidClipFolderMetadata", &[]))?;
    if let Some(v) = folders.get(&key)
        && !v.is_object()
    {
        return Err(locales::message("clips.invalidClipFolderMetadata", &[]));
    }
    if !folders.contains_key(&key) {
        folders.insert(key.clone(), Value::Object(Map::new()));
        created = true;
    }
    let scoped = folders
        .get_mut(&key)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| locales::message("clips.invalidClipFolderMetadata", &[]))?;
    Ok((scoped, created))
}

pub fn clip_store_read_folder<T, F>(path: &Path, folder: &Path, read: F) -> Result<T, String>
where
    F: FnOnce(&Map<String, Value>) -> Result<T, String>,
{
    with_clip_store_lock(path, |full| {
        let mut db = load_store_json(full, 0)?;
        let (scoped, created) = ensure_folder_scope(&mut db, folder)?;
        let out = read(scoped)?;
        if created {
            write_store_json(full, &db)?;
        }
        Ok(out)
    })
}

pub fn clip_store_update_folder<F>(path: &Path, folder: &Path, change: F) -> Result<bool, String>
where
    F: FnOnce(&mut Map<String, Value>) -> Result<bool, String>,
{
    clip_store_update(path, 0, |db| {
        let (scoped, created) = ensure_folder_scope(db, folder)?;
        let changed = change(scoped)?;
        Ok(changed || created)
    })
}

// clip path safety and library folder resolution
const INVALID_FILENAME_CHARS: &[char] = &[
    '"', '<', '>', '|', '\0', '\x01', '\x02', '\x03', '\x04', '\x05', '\x06', '\x07', '\x08',
    '\x09', '\x0a', '\x0b', '\x0c', '\x0d', '\x0e', '\x0f', '\x10', '\x11', '\x12', '\x13',
    '\x14', '\x15', '\x16', '\x17', '\x18', '\x19', '\x1a', '\x1b', '\x1c', '\x1d', '\x1e',
    '\x1f', ':', '*', '?', '\\', '/',
];

pub fn has_invalid_filename_chars(s: &str) -> bool {
    s.chars().any(|c| INVALID_FILENAME_CHARS.contains(&c))
}

pub fn get_safe_filename(raw: &str) -> Option<String> {
    if raw.is_empty() || has_invalid_filename_chars(raw) {
        return None;
    }
    let name = Path::new(raw).file_name()?.to_str()?.trim().to_string();
    if name.is_empty() || name.len() > 255 {
        return None;
    }
    let ext = Path::new(&name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    if !constants::is_allowed_ext(&ext) {
        return None;
    }
    Some(name)
}

pub fn is_game_folder_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 80
        || name.trim() != name
        || name.ends_with('.')
        || has_invalid_filename_chars(name)
        || name.contains('%')
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "screenshots" | "con" | "prn" | "aux" | "nul") {
        return false;
    }
    let bytes = lower.as_bytes();
    if bytes.len() == 4
        && (lower.starts_with("com") || lower.starts_with("lpt"))
        && (b'1'..=b'9').contains(&bytes[3])
    {
        return false;
    }
    true
}

pub fn game_folders(root: &Path) -> Vec<PathBuf> {
    let root = full_path(root);
    let db_path = config::get_db_path();
    let names = clip_store_read_folder(&db_path, &root, |data| {
        let mut out: Vec<String> = data
            .get(GAME_FOLDERS_KEY)
            .and_then(Value::as_object)
            .map(|o| {
                o.keys()
                    .filter(|k| is_game_folder_name(k))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|a| a.to_ascii_lowercase());
        Ok(out)
    })
    .unwrap_or_default();
    let mut dirs = Vec::new();
    for name in names {
        let dir = root.join(name);
        if dir.is_dir() && !is_reparse_point(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

pub fn locate_clip(name: &str, root: &Path) -> PathBuf {
    let direct = root.join(name);
    if direct.is_file() {
        return direct;
    }
    for dir in game_folders(root) {
        let cand = dir.join(name);
        if cand.is_file() {
            return cand;
        }
    }
    direct
}

pub fn resolve_safe_clip_path(raw: &str, folder: Option<&Path>) -> Option<ClipPath> {
    let name = get_safe_filename(raw)?;
    let root = full_path(folder.unwrap_or(&config::get_clip_dir()));
    let full = full_path(&locate_clip(&name, &root));
    let root_str = root.to_string_lossy();
    let prefix = if root_str.ends_with('\\') {
        root_str.to_string()
    } else {
        format!("{root_str}\\")
    };
    if !full
        .to_string_lossy()
        .to_ascii_lowercase()
        .starts_with(&prefix.to_ascii_lowercase())
    {
        return None;
    }
    if full.exists() && is_reparse_point(&full) {
        return None;
    }
    Some(ClipPath { name, full, root })
}

pub fn library_root(dir: &Path) -> PathBuf {
    let full = full_path(dir);
    let configured = full_path(&config::get_clip_dir());
    if full
        .to_string_lossy()
        .eq_ignore_ascii_case(&configured.to_string_lossy())
    {
        return configured;
    }
    if let Some(parent) = full.parent()
        && parent
            .to_string_lossy()
            .eq_ignore_ascii_case(&configured.to_string_lossy())
        && let Some(fname) = full.file_name().and_then(|s| s.to_str())
        && is_game_folder_name(fname)
    {
        return configured;
    }
    full
}

pub fn cache_identity(path: &Path) -> String {
    let full = full_path(path);
    let parent = full.parent().unwrap_or_else(|| Path::new(""));
    let root = library_root(parent);
    let fname = full.file_name().and_then(|s| s.to_str()).unwrap_or("");
    root.join(fname).to_string_lossy().into_owned()
}

pub fn name_taken(candidate: &str, root: &Path) -> bool {
    if root.join(candidate).exists() {
        return true;
    }
    for dir in game_folders(root) {
        if dir.join(candidate).exists() {
            return true;
        }
    }
    false
}

pub fn is_library_clip_name(name: &str) -> bool {
    if name.to_ascii_lowercase().starts_with("_replaykit_") {
        return false;
    }
    get_safe_filename(name).is_some()
}

pub fn list_library_clips(folder: Option<&Path>) -> Vec<Value> {
    let root = full_path(folder.unwrap_or(&config::get_clip_dir()));
    if !root.is_dir() {
        return Vec::new();
    }
    let mut dirs = vec![root.clone()];
    dirs.extend(game_folders(&root));
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || is_reparse_point(&path) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
                continue;
            };
            if !is_library_clip_name(&name) || !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let mtime = filetime_to_unix_secs(meta.last_write_time());
            rows.push(json!({
                "name": name,
                "size": meta.len() as i64,
                "mtime": mtime,
            }));
        }
    }
    rows
}

pub fn favorite_names(folder: &Path) -> HashSet<String> {
    let ui_path = config::get_clip_ui_state_path();
    let mut set = HashSet::new();
    let Ok(text) = fs::read_to_string(&ui_path) else {
        return set;
    };
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return set;
    };
    let key = folder_key(folder);
    let arr = val
        .get("_folders")
        .and_then(|f| f.get(&key))
        .and_then(|s| s.get("favorites"))
        .and_then(Value::as_array)
        .or_else(|| val.get("favorites").and_then(Value::as_array));
    if let Some(items) = arr {
        for item in items {
            if let Some(s) = item.as_str() {
                set.insert(s.to_ascii_lowercase());
            }
        }
    }
    set
}

pub fn invalidate_clips_cache() {
    let mut cm = state().clips_meta.lock().unwrap();
    cm.clips_db_cache = None;
    cm.clips_db_cache_sig.clear();
    cm.clip_index_cache = None;
    cm.clip_index_cache_sig.clear();
}

pub fn mark_compressed(
    root: &Path,
    clip_name: &str,
    mode: &str,
    mtime_ticks: i64,
    pre_bytes: i64,
) -> Result<(), String> {
    let db_path = config::get_db_path();
    clip_store_update_folder(&db_path, root, |db| {
        let entry = db
            .entry(clip_name.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        let obj = entry.as_object_mut().unwrap();
        obj.insert("cmp_mode".into(), json!(mode));
        obj.insert("cmp_mtime".into(), json!(mtime_ticks));
        obj.insert("cmp_pre".into(), json!(pre_bytes));
        Ok(true)
    })?;
    invalidate_clips_cache();
    Ok(())
}

pub fn clear_compressed(root: &Path, clip_name: &str) {
    let db_path = config::get_db_path();
    let _ = clip_store_update_folder(&db_path, root, |db| {
        let Some(obj) = db.get_mut(clip_name).and_then(Value::as_object_mut) else {
            return Ok(false);
        };
        let a = obj.remove("cmp_mode").is_some();
        let b = obj.remove("cmp_mtime").is_some();
        let c = obj.remove("cmp_pre").is_some();
        Ok(a || b || c)
    });
    invalidate_clips_cache();
}

pub fn follow_link(root: &Path, path: &Path, previous_identity: Option<&str>) -> bool {
    let Some(prev) = previous_identity.filter(|s| !s.is_empty()) else {
        return true;
    };
    let root_full = full_path(root);
    let prefix = {
        let s = root_full.to_string_lossy();
        if s.ends_with('\\') { s.to_string() } else { format!("{s}\\") }
    };
    let path_str = path.to_string_lossy();
    if !path_str
        .to_ascii_lowercase()
        .starts_with(&prefix.to_ascii_lowercase())
    {
        return true;
    }
    let Some(current) = file_identity(path) else {
        return false;
    };
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let rel = &path_str[prefix.len()..];
    let db_path = config::get_db_path();
    clip_store_update_folder(&db_path, &root_full, |db| {
        let files_id = db
            .get(FILES_KEY)
            .and_then(Value::as_object)
            .and_then(|f| f.get(rel))
            .and_then(Value::as_str)
            .map(str::to_string);
        let Some(entry) = db.get_mut(name).and_then(Value::as_object_mut) else {
            return Ok(false);
        };
        if !entry.get("url").is_some_and(Value::is_string) {
            return Ok(false);
        }
        let known = entry
            .get(LINK_IDENTITY_KEY)
            .and_then(Value::as_str)
            .map(str::to_string)
            .or(files_id);
        if let Some(k) = known
            && k != prev
        {
            return Ok(false);
        }
        entry.insert(LINK_IDENTITY_KEY.into(), Value::String(current.clone()));
        Ok(true)
    })
    .is_ok()
}

pub fn replace_clip_file(
    request_id: &str,
    temporary: &Path,
    source: &Path,
    expected_size: u64,
    expected_write_ft: u64,
    expected_version: Option<&str>,
) -> Result<Option<String>, String> {
    if crate::editor::job_coordinator::is_cancelled(request_id) {
        return Err("Cancelled".into());
    }
    let tmp_len = fs::metadata(temporary)
        .map_err(|e| e.to_string())?
        .len();
    if tmp_len == 0 {
        return Err(locales::message("clips.encoderOutputIsEmpty", &[]));
    }
    let mut staged = temporary.to_path_buf();
    let cross_vol = !path_root(temporary).eq_ignore_ascii_case(&path_root(source));
    let res = (|| -> Result<Option<String>, String> {
        if cross_vol {
            let parent = source.parent().unwrap_or_else(|| Path::new("."));
            let ext = source
                .extension()
                .and_then(|s| s.to_str())
                .map(|e| format!(".{e}"))
                .unwrap_or_default();
            staged = parent.join(format!("_replaykit_finalize_{}{ext}", Uuid::new_v4().simple()));
            let mut input = File::open(temporary).map_err(|e| e.to_string())?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged)
                .map_err(|e| e.to_string())?;
            let mut buf = [0u8; 65536];
            loop {
                let n = input.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                if crate::editor::job_coordinator::is_cancelled(request_id) {
                    return Err("Cancelled".into());
                }
                output.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            }
            output.sync_all().map_err(|e| e.to_string())?;
        }
        let mut prev_id: Option<String> = None;
        let staged_ref = staged.clone();
        crate::editor::job_coordinator::commit(request_id, || {
            let meta = fs::metadata(source)
                .map_err(|_| locales::message("clips.theSourceClipChangedDuringProcessing", &[]))?;
            if meta.len() != expected_size
                || meta.last_write_time() != expected_write_ft
                || expected_version.is_some_and(|ev| file_version(source).as_deref() != Some(ev))
            {
                return Err(locales::message("clips.theSourceClipChangedDuringProcessing", &[]));
            }
            prev_id = file_identity(source);
            win32::move_file_replace(&staged_ref, source).map_err(|e| e.to_string())?;
            Ok(())
        })?;
        Ok(prev_id)
    })();
    if staged != temporary && staged.exists() {
        let _ = fs::remove_file(&staged);
    }
    res
}

// upload job state helpers backed by state().upload_state
pub fn new_request_id() -> String {
    Uuid::new_v4().simple().to_string()
}

#[derive(Default)]
pub struct JobUpdate<'a> {
    pub state: Option<&'a str>,
    pub active: Option<bool>,
    pub clip_name: Option<&'a str>,
    pub started_at: Option<i64>,
    pub url: Option<&'a str>,
    pub error: Option<&'a str>,
    pub message: Option<&'a str>,
    pub phase: Option<&'a str>,
    pub percent: Option<i32>,
    pub kind: Option<&'a str>,
    pub cancel_requested: Option<bool>,
}

fn apply_job_update(target: &mut UploadJobRecord, upd: &JobUpdate<'_>) {
    if let Some(v) = upd.state { target.state = v.to_string(); }
    if let Some(v) = upd.active { target.active = v; }
    if let Some(v) = upd.clip_name { target.clip_name = v.to_string(); }
    if let Some(v) = upd.started_at { target.started_at = v; }
    if let Some(v) = upd.url { target.url = v.to_string(); }
    if let Some(v) = upd.error { target.error = v.to_string(); }
    if let Some(v) = upd.message { target.message = v.to_string(); }
    if let Some(v) = upd.phase { target.phase = v.to_string(); }
    if let Some(v) = upd.percent { target.percent = v; }
    if let Some(v) = upd.kind { target.kind = v.to_string(); }
    if let Some(v) = upd.cancel_requested { target.cancel_requested = v; }
}

pub fn set_upload_state(request_id: &str, upd: JobUpdate<'_>) {
    let mut us = state().upload_state.lock().unwrap();
    let now_ms = now_unix_ms();
    let eff_id = if !request_id.trim().is_empty() {
        request_id.to_string()
    } else {
        us.upload.request_id.clone()
    };
    let latest_copy = if !eff_id.is_empty() {
        let entry = us.jobs.entry(eff_id.clone()).or_insert_with(|| UploadJobRecord {
            request_id: eff_id.clone(),
            ..Default::default()
        });
        apply_job_update(entry, &upd);
        entry.request_id = eff_id.clone();
        if entry.started_at == 0 {
            entry.started_at = now_ms;
        }
        entry.updated_at = now_ms;
        entry.clone()
    } else {
        apply_job_update(&mut us.upload, &upd);
        us.upload.updated_at = now_ms;
        us.upload.clone()
    };
    let cutoff = now_ms - 10 * 60 * 1000;
    us.jobs.retain(|_, j| j.active || j.updated_at == 0 || j.updated_at >= cutoff);
    let chosen = us
        .jobs
        .values()
        .filter(|j| j.active)
        .max_by_key(|j| j.updated_at)
        .cloned();
    us.upload = chosen.unwrap_or(latest_copy);
}

pub fn active_upload_jobs_count() -> usize {
    let us = state().upload_state.lock().unwrap();
    us.jobs.values().filter(|j| j.active).count()
}

pub fn cancel_upload_job(request_id: &str) -> bool {
    if request_id.is_empty() {
        return false;
    }
    crate::editor::job_coordinator::cancel(request_id)
}

pub fn enumerate_stale_temp_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in [constants::compress_tmp_dir(), constants::scratch_dir()] {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                files.push(p);
            }
        }
    }
    let clip_dir = config::get_clip_dir();
    if let Ok(entries) = fs::read_dir(&clip_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && let Some(n) = p.file_name().and_then(|s| s.to_str())
                && n.to_ascii_lowercase().starts_with("_replaykit_")
            {
                files.push(p);
            }
        }
    }
    files
}

// clip cache helpers
fn cache_gate() -> &'static Mutex<()> {
    static GATE: OnceLock<Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(()))
}

fn cache_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{16}$").unwrap())
}

pub fn clip_cache_kind_dir(kind: &str) -> PathBuf {
    constants::cache_dir().join(kind)
}

pub fn clip_cache_is_valid_key(key: &str) -> bool {
    cache_key_re().is_match(key)
}

pub fn clip_cache_key_for(name: &str, path: &Path, tag: &str) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let ident = cache_identity(path).to_uppercase();
    let ticks = filetime_to_dotnet_ticks(meta.last_write_time());
    let input = format!("{ident}|{name}|{}|{ticks}|{tag}", meta.len());
    let digest = crate::clips::util::sha1_digest(input.as_bytes());
    Some(digest[..8].iter().map(|b| format!("{b:02x}")).collect())
}

pub fn clip_cache_touch(path: &Path) {
    touch_path_now(path);
}

struct CacheEntry {
    path: PathBuf,
    is_dir: bool,
    import: bool,
    bytes: i64,
    last_use: SystemTime,
    busy: bool,
}

fn dir_size_bytes(dir: &Path) -> i64 {
    let mut total = 0i64;
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            total += dir_size_bytes(&p);
        } else if let Ok(m) = e.metadata() {
            total += m.len() as i64;
        }
    }
    total
}

fn collect_cache_entries() -> Vec<CacheEntry> {
    let mut list = Vec::new();
    let now = SystemTime::now();
    let referenced = crate::editor::drafts::referenced_assets();
    let editor_open = crate::editor::job_coordinator::has_open_editor();
    let Ok(kinds) = fs::read_dir(constants::cache_dir()) else {
        return list;
    };
    for kind_entry in kinds.flatten() {
        let kind_path = kind_entry.path();
        if !kind_path.is_dir() {
            continue;
        }
        let kind_name = kind_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_import_kind = matches!(kind_name.as_str(), "imports" | "media" | "videos");
        let Ok(children) = fs::read_dir(&kind_path) else {
            continue;
        };
        for child in children.flatten() {
            let cp = child.path();
            let Ok(meta) = child.metadata() else { continue };
            let last_use = meta.modified().unwrap_or(UNIX_EPOCH);
            let age = now.duration_since(last_use).unwrap_or_default().as_secs();
            if cp.is_dir() {
                let done = cp.join(CACHE_DONE_MARKER).is_file();
                let cp_lower = cp.to_string_lossy().to_ascii_lowercase();
                let held = is_import_kind
                    && (editor_open
                        || referenced.as_ref().is_none_or(|r| r.contains(&cp_lower)));
                list.push(CacheEntry {
                    bytes: dir_size_bytes(&cp),
                    path: cp,
                    is_dir: true,
                    import: is_import_kind,
                    last_use,
                    busy: held || (!done && age < CACHE_UNFINISHED_GRACE_SECS),
                });
            } else {
                let is_tmp = cp
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".tmp");
                list.push(CacheEntry {
                    bytes: meta.len() as i64,
                    path: cp,
                    is_dir: false,
                    import: false,
                    last_use,
                    busy: is_tmp && age < CACHE_UNFINISHED_GRACE_SECS,
                });
            }
        }
    }
    list
}

fn remove_cache_entry(entry: &CacheEntry) -> bool {
    let do_del = || -> bool {
        if entry.is_dir {
            fs::remove_dir_all(&entry.path).is_ok()
        } else {
            fs::remove_file(&entry.path).is_ok()
        }
    };
    if entry.import {
        crate::editor::job_coordinator::remove_unused_import(do_del)
    } else {
        do_del()
    }
}

fn same_path_ci(a: &Path, b: &Path) -> bool {
    let sa = a.to_string_lossy();
    let sb = b.to_string_lossy();
    sa.trim_end_matches('\\')
        .eq_ignore_ascii_case(sb.trim_end_matches('\\'))
}

pub fn clip_cache_prune(keep: &Path) {
    let _g = cache_gate().lock().unwrap();
    let mut entries = collect_cache_entries();
    let now = SystemTime::now();
    let mut total: i64 = entries.iter().map(|e| e.bytes).sum();
    let mut kept_entries = Vec::with_capacity(entries.len());
    for entry in entries.drain(..) {
        let idle = now.duration_since(entry.last_use).unwrap_or_default().as_secs();
        if !entry.busy && !same_path_ci(&entry.path, keep) && idle > CACHE_MAX_IDLE_SECS {
            if remove_cache_entry(&entry) {
                total -= entry.bytes;
                continue;
            }
        }
        kept_entries.push(entry);
    }
    if total <= CACHE_BUDGET_BYTES {
        return;
    }
    kept_entries.sort_by_key(|e| e.last_use);
    for entry in &kept_entries {
        if total <= CACHE_BUDGET_BYTES {
            break;
        }
        if !entry.busy && !same_path_ci(&entry.path, keep) && remove_cache_entry(entry) {
            total -= entry.bytes;
        }
    }
}

pub fn clip_cache_total_bytes() -> i64 {
    let _g = cache_gate().lock().unwrap();
    collect_cache_entries().iter().map(|e| e.bytes).sum()
}

pub fn clip_cache_clear() -> (i64, usize) {
    let _g = cache_gate().lock().unwrap();
    let mut removed = 0usize;
    let mut freed = 0i64;
    for entry in collect_cache_entries() {
        if !entry.busy && remove_cache_entry(&entry) {
            removed += 1;
            freed += entry.bytes;
        }
    }
    (freed, removed)
}

// mp4 box reader
#[derive(Clone, Debug)]
pub struct Mp4Track {
    pub id: u32,
    pub audio: bool,
    pub video: bool,
    pub handler_name: String,
    pub timescale: u32,
    pub sample_entry: String,
    pub channels: i32,
}

#[derive(Clone, Copy)]
struct Mp4Box {
    kind: [u8; 4],
    payload_start: u64,
    end: u64,
}

fn read_exact_at<R: Read + Seek>(s: &mut R, pos: u64, buf: &mut [u8]) -> bool {
    s.seek(SeekFrom::Start(pos)).is_ok() && s.read_exact(buf).is_ok()
}

fn boxes_in<R: Read + Seek>(s: &mut R, start: u64, end: u64) -> Vec<Mp4Box> {
    let mut out = Vec::new();
    let mut pos = start;
    let mut head = [0u8; 8];
    while pos + 8 <= end {
        if !read_exact_at(s, pos, &mut head) {
            break;
        }
        let mut size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        let kind = [head[4], head[5], head[6], head[7]];
        let mut header = 8u64;
        if size == 1 {
            let mut ext = [0u8; 8];
            if !read_exact_at(s, pos + 8, &mut ext) {
                break;
            }
            size = u64::from_be_bytes(ext);
            header = 16;
        } else if size == 0 {
            size = end - pos;
        }
        if size < header || size > end - pos {
            break;
        }
        out.push(Mp4Box {
            kind,
            payload_start: pos + header,
            end: pos + size,
        });
        pos += size;
    }
    out
}

fn find_box<R: Read + Seek>(s: &mut R, start: u64, end: u64, kind: &[u8; 4]) -> Option<Mp4Box> {
    boxes_in(s, start, end).into_iter().find(|b| &b.kind == kind)
}

pub fn mp4_read_tracks(path: &Path) -> Option<Vec<Mp4Track>> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let moov = find_box(&mut f, 0, len, b"moov")?;
    let mut tracks = Vec::new();
    let mut buf = [0u8; 64];
    for trak in boxes_in(&mut f, moov.payload_start, moov.end) {
        if &trak.kind != b"trak" {
            continue;
        }
        let Some(tkhd) = find_box(&mut f, trak.payload_start, trak.end, b"tkhd") else {
            continue;
        };
        let Some(mdia) = find_box(&mut f, trak.payload_start, trak.end, b"mdia") else {
            continue;
        };
        let Some(hdlr) = find_box(&mut f, mdia.payload_start, mdia.end, b"hdlr") else {
            continue;
        };
        if hdlr.payload_start + 12 > hdlr.end || !read_exact_at(&mut f, hdlr.payload_start + 8, &mut buf[..4]) {
            continue;
        }
        let handler = &buf[..4];
        let is_audio = handler == b"soun";
        let is_video = handler == b"vide";
        let mut handler_name = String::new();
        if is_audio && hdlr.payload_start + 24 < hdlr.end {
            let n = (hdlr.end - (hdlr.payload_start + 24)).min(64) as usize;
            if read_exact_at(&mut f, hdlr.payload_start + 24, &mut buf[..n]) {
                let end = buf[..n].iter().position(|&b| b == 0).unwrap_or(n);
                handler_name = String::from_utf8_lossy(&buf[..end]).into_owned();
            }
        }
        let mut timescale = 0u32;
        if let Some(mdhd) = find_box(&mut f, mdia.payload_start, mdia.end, b"mdhd")
            && mdhd.payload_start + 1 <= mdhd.end
            && read_exact_at(&mut f, mdhd.payload_start, &mut buf[..1])
        {
            let ts_off = mdhd.payload_start + if buf[0] == 1 { 20 } else { 12 };
            if ts_off + 4 <= mdhd.end && read_exact_at(&mut f, ts_off, &mut buf[..4]) {
                timescale = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
            }
        }
        let mut sample_entry = String::new();
        let mut channels = 0i32;
        if let Some(minf) = find_box(&mut f, mdia.payload_start, mdia.end, b"minf")
            && let Some(stbl) = find_box(&mut f, minf.payload_start, minf.end, b"stbl")
            && let Some(stsd) = find_box(&mut f, stbl.payload_start, stbl.end, b"stsd")
            && stsd.payload_start + 16 <= stsd.end
        {
            if read_exact_at(&mut f, stsd.payload_start + 12, &mut buf[..4]) {
                sample_entry = String::from_utf8_lossy(&buf[..4]).into_owned();
            }
            if is_audio
                && stsd.payload_start + 34 <= stsd.end
                && read_exact_at(&mut f, stsd.payload_start + 24, &mut buf[..10])
                && u16::from_be_bytes([buf[0], buf[1]]) < 2
            {
                channels = u16::from_be_bytes([buf[8], buf[9]]) as i32;
            }
        }
        if !read_exact_at(&mut f, tkhd.payload_start, &mut buf[..4]) {
            continue;
        }
        let version = buf[0];
        if version != 0 && version != 1 {
            continue;
        }
        let id_off = tkhd.payload_start + if version == 0 { 12 } else { 20 };
        let group_off = tkhd.payload_start + if version == 0 { 34 } else { 46 };
        if group_off + 2 > tkhd.end || !read_exact_at(&mut f, id_off, &mut buf[..4]) {
            continue;
        }
        let id = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        tracks.push(Mp4Track {
            id,
            audio: is_audio,
            video: is_video,
            handler_name,
            timescale,
            sample_entry,
            channels,
        });
    }
    Some(tracks)
}

pub fn mp4_audio_sample_rates(path: &Path) -> Vec<i32> {
    mp4_read_tracks(path)
        .map(|tracks| {
            tracks
                .into_iter()
                .filter(|t| t.audio)
                .map(|t| if t.timescale > 0 { t.timescale as i32 } else { 48000 })
                .collect()
        })
        .unwrap_or_default()
}

pub fn mp4_audio_sample_entries(path: &Path) -> Vec<String> {
    mp4_read_tracks(path)
        .map(|tracks| {
            tracks
                .into_iter()
                .filter(|t| t.audio)
                .map(|t| t.sample_entry)
                .collect()
        })
        .unwrap_or_default()
}

// loudest sample every 40ms of 8khz mono s16le raw audio scaled to 0-255, matching ClipAudioTracks.WritePeaks
pub fn write_peaks_from_raw(raw_path: &Path, json_path: &Path) -> io::Result<f64> {
    const PEAK_SAMPLE_RATE: i32 = 8000;
    const PEAK_RATE: i32 = 25;
    let bucket = (PEAK_SAMPLE_RATE / PEAK_RATE) as usize;
    let mut peaks: Vec<i32> = Vec::new();
    let mut samples: i64 = 0;
    let mut max_val: i32 = 0;
    let mut in_bucket: usize = 0;

    let mut f = File::open(raw_path)?;
    let mut buf = vec![0u8; 65536];
    loop {
        let mut got = 0usize;
        while got < buf.len() {
            let n = f.read(&mut buf[got..])?;
            if n == 0 {
                break;
            }
            got += n;
        }
        if got < 2 {
            break;
        }
        let mut i = 0;
        while i + 1 < got {
            let sample = i16::from_le_bytes([buf[i], buf[i + 1]]) as i32;
            let abs_s = sample.abs();
            if abs_s > max_val {
                max_val = abs_s;
            }
            samples += 1;
            in_bucket += 1;
            if in_bucket == bucket {
                peaks.push(((max_val as i64 * 255 / 32767) as i32).min(255));
                max_val = 0;
                in_bucket = 0;
            }
            i += 2;
        }
        if got < buf.len() {
            break;
        }
    }
    if in_bucket > 0 {
        peaks.push(((max_val as i64 * 255 / 32767) as i32).min(255));
    }
    let duration = samples as f64 / PEAK_SAMPLE_RATE as f64;
    let dur_str = fmt_num(duration, 3);
    let peaks_str: Vec<String> = peaks.iter().map(|p| p.to_string()).collect();
    let json = format!(
        "{{\"rate\":{PEAK_RATE},\"duration\":{dur_str},\"peaks\":[{}]}}",
        peaks_str.join(",")
    );
    fs::write(json_path, json)?;
    Ok(duration)
}

// invariant decimal formatting with up to `decimals` places and no trailing zeros or -0
pub fn fmt_num(v: f64, decimals: usize) -> String {
    let s = format!("{v:.decimals$}");
    let trimmed = if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        &s
    };
    if trimmed == "-0" || trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

// settings readers with exact ReplaykitSettings defaults
pub fn setting_storage_limit_gb() -> i64 {
    config::read_settings_raw()
        .get("storageLimitGb")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0)
}

pub fn setting_compress_skip_favorites() -> bool {
    config::read_settings_raw()
        .get("compressSkipFavorites")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn setting_storage_compression_type() -> String {
    let v = config::read_settings_raw()
        .get("storageCompressionType")
        .and_then(Value::as_str)
        .unwrap_or("fast")
        .to_ascii_lowercase();
    if v == "smaller" { "smaller".into() } else { "fast".into() }
}

pub fn setting_trim_gpu_encode() -> bool {
    config::read_settings_raw()
        .get("trimGpuEncode")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn setting_codec_preference() -> String {
    config::read_settings_raw()
        .get("codecPreference")
        .and_then(Value::as_str)
        .unwrap_or(crate::shared_values::DEFAULT_CODEC_PREFERENCE)
        .to_string()
}

pub fn screenshots_folder(clip_folder: Option<&Path>, create: bool) -> Result<PathBuf, String> {
    let root = full_path(clip_folder.unwrap_or(&config::get_clip_dir()));
    if !root.is_dir() {
        return Err(locales::message("common.clipFolderNotFound", &[]));
    }
    let folder = root.join("Screenshots");
    if folder.is_file() {
        return Err(locales::message("clips.theScreenshotsFolderIsOccupiedBy", &[]));
    }
    if folder.is_dir() && is_reparse_point(&folder) {
        return Err(locales::message("clips.theScreenshotsFolderCannotBeA", &[]));
    }
    if create {
        fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    }
    if folder.is_dir() && is_reparse_point(&folder) {
        return Err(locales::message("clips.theScreenshotsFolderCannotBeA", &[]));
    }
    Ok(folder)
}

pub fn delete_clip_verified(
    clip: &ClipPath,
    expected_size: u64,
    expected_write_ft: u64,
    protect_favorites_in: &Path,
    expected_version: &str,
) -> (u16, String) {
    let favs = favorite_names(protect_favorites_in);
    if favs.contains(&clip.name.to_ascii_lowercase()) {
        return (409, locales::message("clips.favoritesChangedInAnotherViewReload", &[]));
    }
    let req_id = new_request_id();
    let Some(_res) = crate::editor::job_coordinator::try_reserve(
        &req_id,
        &clip.name,
        &clip.full,
        "delete",
        None,
        None,
    )
    .ok()
    else {
        return (409, locales::message("clips.clipHasOperationRunning", &[]));
    };
    let Ok(meta) = fs::metadata(&clip.full) else {
        return (404, locales::message("common.clipNotFound", &[]));
    };
    if meta.len() != expected_size
        || meta.last_write_time() != expected_write_ft
        || file_version(&clip.full).as_deref() != Some(expected_version)
    {
        return (409, locales::message("common.theSelectedClipChangedReviewThe", &[]));
    }
    if let Err(e) = fs::remove_file(&clip.full) {
        log::write(&format!("delete_clip_verified({}): {e}", clip.name));
        return (500, e.to_string());
    }
    crate::editor::drafts::forget(&clip.full);
    invalidate_clips_cache();
    (200, String::new())
}

pub fn state_file_path(file: &str) -> PathBuf {
    state_layout::resolve(&config::get_replaykit_root(), file)
}

pub fn ensure_handle_valid(file: &File) -> bool {
    let raw = file.as_raw_handle();
    !raw.is_null() && raw != INVALID_HANDLE_VALUE.0 as *mut _
}

// unused helper suppression for HashMap import if needed
#[allow(dead_code)]
pub fn _ignore_map(_: &HashMap<String, String>) {}
