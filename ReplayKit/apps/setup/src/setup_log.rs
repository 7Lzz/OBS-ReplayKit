// append-only file log for the windowed installer / uninstaller, so a step that fails quietly still leaves something on disk to diagnose; the headless --update/--cleanup paths keep their own OBSReplayKitUpdate.log
use chrono::Local;
use replaykit_shared::windows_env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static GATE: Mutex<()> = Mutex::new(());
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

// %TEMP%\ReplayKit\logs\setup_<timestamp>.log -- resolved once on first use so every line in one run shares a file.
pub fn path() -> PathBuf {
    LOG_PATH
        .get_or_init(|| {
            let dir = windows_env::temp_logs();
            let _ = fs::create_dir_all(&dir);
            let stamp = Local::now().format("%Y%m%d-%H%M%S");
            dir.join(format!("setup_{stamp}.log"))
        })
        .clone()
}

pub fn line(message: &str) {
    let _guard = GATE.lock().unwrap_or_else(|e| e.into_inner());
    let p = path();
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let stamp = Local::now().format("%H:%M:%S");
        let _ = writeln!(f, "[{stamp}] {message}");
    }
}
