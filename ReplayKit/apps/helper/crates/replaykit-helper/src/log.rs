// helper debug logging (off by default, following debugLoggingEnabled), capped persistent logs, and crash reporting
use crate::state::{constants, state};
use chrono::{Local, Utc};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

const CAPPED_LOG_BYTES: u64 = 512 * 1024;

fn log_path(area: &str) -> PathBuf {
    match area {
        "upload" => constants::upload_log_path(),
        "compress" => constants::compress_log_path(),
        _ => constants::helper_log_path(),
    }
}

pub fn write(msg: &str) {
    write_area(msg, "helper", "");
}

pub fn write_area(msg: &str, area: &str, request_id: &str) {
    let s = state();
    if !s.log_enabled.load(Ordering::Relaxed) {
        return;
    }
    let dir = constants::log_dir();
    let _ = fs::create_dir_all(&dir);
    let rid = if request_id.is_empty() {
        String::new()
    } else {
        format!(" request={request_id}")
    };
    let line = format!("[{}] area={area}{rid} {msg}\r\n", Local::now().to_rfc3339());
    // serialize file appends across worker threads to avoid sharing violations
    let _guard = s.log_lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path(area)) {
        let _ = f.write_all(line.as_bytes());
    }
}

// for a log that is written whether or not debug logging is on: past its limit the older half goes, so it cannot grow for as long as the install lives
pub fn append_capped(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(path)
        && meta.len() > CAPPED_LOG_BYTES
        && let Ok(all) = fs::read(path)
    {
        let start_search = all.len().saturating_sub((CAPPED_LOG_BYTES / 2) as usize);
        let from = all[start_search..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| start_search + p + 1)
            .unwrap_or(all.len());
        let _ = fs::write(path, &all[from..]);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = write!(f, "{line}\r\n");
    }
}

pub fn write_crash_report(kind: &str, message: &str, terminating: bool) {
    static CRASH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let Ok(appdata) = std::env::var("APPDATA") else { return };
    if appdata.trim().is_empty() {
        return;
    }
    let dir = PathBuf::from(appdata).join("obs-studio").join("crashes").join("replaykit");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("replaykit-helper.log");
    let _guard = CRASH_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = write!(
            f,
            "[{}] kind={} terminating={}\r\n{}\r\n",
            Utc::now().to_rfc3339(),
            kind,
            terminating,
            message
        );
    }
}
