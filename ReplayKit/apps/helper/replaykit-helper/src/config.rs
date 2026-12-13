// atomic WriteThrough UTF-8 file writes, helper config reload, runtime directory paths, and startup log cleanup
use crate::shared::{state_layout, windows_env};
use crate::shared_values::{
    REPLAYKIT_FOLDER_NAME, STATE_LAYOUT_CLIPS_DB_FILE, STATE_LAYOUT_CLIPS_INDEX_FILE,
    STATE_LAYOUT_SETTINGS_FILE,
};
use crate::state::{constants, state};
use serde_json::{Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;

// the text is on disk before the rename that puts it in place: a rename can reach the disk ahead of unflushed data, and a power cut then leaves a file of zeros where the settings were
fn write_flushed(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_WRITE_THROUGH)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn volume_root(path: &Path) -> String {
    let s = path.to_string_lossy();
    let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        trimmed[..2].to_ascii_lowercase()
    } else {
        String::new()
    }
}

// UTF-8 (no BOM) text writer through a per-call-unique temp file in the scratch dir then an atomic replace, so a concurrent reader never sees a half-written file and a crash between write and rename never leaves a stray .tmp next to a real file
pub fn write_utf8(path: &Path, text: &str) -> std::io::Result<()> {
    let scratch = constants::scratch_dir();
    fs::create_dir_all(&scratch)?;
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let tmp = scratch.join(format!("{fname}.{}.tmp", Uuid::new_v4().simple()));
    let mut side_temp: Option<PathBuf> = None;

    let res = (|| -> std::io::Result<()> {
        write_flushed(&tmp, text)?;
        if volume_root(path) == volume_root(&tmp) {
            match crate::win32::move_file_replace(&tmp, path) {
                Ok(()) => return Ok(()),
                // ERROR_NOT_SAME_DEVICE (17): NTFS volume mount point under the same drive letter
                Err(e) if e.raw_os_error() == Some(17) => {}
                Err(e) => return Err(e),
            }
        }
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let st = parent.join(format!(".{fname}.{}.tmp", Uuid::new_v4().simple()));
        write_flushed(&st, text)?;
        side_temp = Some(st.clone());
        crate::win32::move_file_replace(&st, path)?;
        Ok(())
    })();

    let _ = fs::remove_file(&tmp);
    if let Some(st) = side_temp {
        let _ = fs::remove_file(&st);
    }
    res
}

pub fn get_user_profile() -> PathBuf {
    std::env::var("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\Users\Default"))
}

pub fn get_default_clip_dir() -> PathBuf {
    windows_env::default_clip_dir()
}

// dock HTML lives under OBS ReplayKit's consolidated runtime tree inside OBS Studio's config root. prefer %APPDATA% because roaming profiles can redirect it to a non-default location; fall back to the USERPROFILE default when APPDATA isn't set.
pub fn get_default_dock_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata)
            .join("obs-studio")
            .join(REPLAYKIT_FOLDER_NAME)
            .join("obs-custom-dock");
    }
    get_user_profile()
        .join("AppData")
        .join("Roaming")
        .join("obs-studio")
        .join(REPLAYKIT_FOLDER_NAME)
        .join("obs-custom-dock")
}

pub fn get_dock_dir() -> PathBuf {
    get_default_dock_dir()
}

pub fn get_replaykit_root() -> PathBuf {
    if let Some(script_dir) = get_script_dir()
        && let Some(root) = Path::new(&script_dir).parent().and_then(|p| p.parent())
        && root.exists()
    {
        return root.to_path_buf();
    }
    constants::replaykit_root_from_helper()
}

pub fn get_settings_path() -> PathBuf {
    state_layout::resolve(&get_replaykit_root(), STATE_LAYOUT_SETTINGS_FILE)
}

pub fn get_db_path() -> PathBuf {
    state_layout::resolve(&get_replaykit_root(), STATE_LAYOUT_CLIPS_DB_FILE)
}

pub fn get_clip_index_path() -> PathBuf {
    state_layout::resolve(&get_replaykit_root(), STATE_LAYOUT_CLIPS_INDEX_FILE)
}

pub fn get_clip_ui_state_path() -> PathBuf {
    constants::user_state_dir().join("clips_state.json")
}

pub fn get_script_dir() -> Option<String> {
    state()
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .config
        .get("scriptDir")
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn resolve_dir(value: Option<&str>, fallback: PathBuf) -> PathBuf {
    match value {
        Some(s) if !s.trim().is_empty() => PathBuf::from(s.trim()),
        _ => fallback,
    }
}

// the folder picked in ReplayKit Settings wins over helper_config's clipDir; cached on the settings file mtime because the clip listing calls this per request
fn clip_dir_from_settings() -> Option<String> {
    static CACHE: OnceLock<Mutex<(Option<SystemTime>, Option<String>)>> = OnceLock::new();
    let path = get_settings_path();
    let mtime = fs::metadata(&path).ok()?.modified().ok()?;
    let mut guard = CACHE.get_or_init(|| Mutex::new((None, None))).lock().unwrap_or_else(|e| e.into_inner());
    if guard.0 != Some(mtime) {
        let text = fs::read_to_string(&path).ok()?;
        let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        let val: Value = serde_json::from_str(clean).ok()?;
        guard.1 = val.get("clipDir").and_then(Value::as_str).map(str::to_string);
        guard.0 = Some(mtime);
    }
    guard.1.clone()
}

pub fn get_clip_dir() -> PathBuf {
    if let Some(from_settings) = clip_dir_from_settings() {
        return resolve_dir(Some(&from_settings), get_default_clip_dir());
    }
    let from_cfg = state()
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .config
        .get("clipDir")
        .and_then(Value::as_str)
        .map(str::to_string);
    resolve_dir(from_cfg.as_deref(), get_default_clip_dir())
}

pub fn read_settings_raw() -> Map<String, Value> {
    let path = get_settings_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return Map::new();
    };
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    serde_json::from_str::<Value>(clean)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

// runs once at helper startup, before this session has written a line -- clears *.log files left from prior sessions so debug logging left on overnight doesn't slowly fill %TEMP%. gated on its own setting rather than log_enabled, since old logs from a session where logging was on still need cleaning up.
pub fn clear_logs_at_startup() {
    let settings = read_settings_raw();
    let auto_del = settings
        .get("autoDeleteLogsOnLaunch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // the option sits under debug logging in the settings and is greyed out while that is off, so it only acts while debug logging is on
    let debug_on = settings
        .get("debugLoggingEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !auto_del || !debug_on {
        return;
    }
    let dir = constants::log_dir();
    let Ok(entries) = fs::read_dir(&dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
        if !name.to_ascii_lowercase().ends_with(".log") {
            continue;
        }
        // the logs of the installer are not helper logs: the installer starts OBS as its last step, so deleting them here loses the one record of what the install did. they go once they are a week old instead
        if name.to_ascii_lowercase().starts_with("setup_")
            && let Ok(meta) = entry.metadata()
            && let Ok(mtime) = meta.modified()
            && now.duration_since(mtime).unwrap_or_default() < Duration::from_secs(7 * 86_400)
        {
            continue;
        }
        let _ = fs::remove_file(&path);
    }
}

// re-reads helper_config.json when its mtime changes so updates are picked up without restarting the helper; runs at the top of every request so the unchanged fast path is one metadata check
pub fn load_config() {
    let path = {
        let g = state().config.lock().unwrap_or_else(|e| e.into_inner());
        if g.config_path.as_os_str().is_empty() {
            return;
        }
        g.config_path.clone()
    };
    let Ok(meta) = fs::metadata(&path) else { return };
    let Ok(mtime) = meta.modified() else { return };
    {
        let g = state().config.lock().unwrap_or_else(|e| e.into_inner());
        if g.config_mtime == Some(mtime) {
            return;
        }
    }
    let mut cfg = state().config.lock().unwrap_or_else(|e| e.into_inner());
    // re-check now that we hold the lock -- another thread may have already reloaded while we waited
    if cfg.config_mtime == Some(mtime) {
        return;
    }
    let Ok(text) = fs::read_to_string(&path) else { return };
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(clean) else { return };
    let log_en = obj
        .get("loggingEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(constants::DEFAULT_LOG_ENABLED);
    state().log_enabled.store(log_en, Ordering::Relaxed);
    cfg.config = obj;
    cfg.config_mtime = Some(mtime);
    drop(cfg);

    {
        let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
        cm.clips_db_cache = None;
        cm.clips_db_cache_sig.clear();
        cm.clip_index_cache = None;
        cm.clip_index_cache_sig.clear();
        cm.clip_index_repair_queued = true;
    }
    crate::clips::invalidate_clips_cache();
    crate::clips::clip_folder_worker::start_watcher();
}
