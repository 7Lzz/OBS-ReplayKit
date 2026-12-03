// cached setup executable inspection, integrity verification and GitHub re-download repair
use crate::locales;
use crate::log;
use crate::notifications;
use crate::shared::windows_env;
use crate::update::uninstall;
use crate::update::updater;
use crate::win32;
use chrono::Utc;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const MIN_BYTES: u64 = crate::shared_values::MIN_INSTALLER_EXE_BYTES;
const NOTICE_KEY: &str = "setup-file-missing";

#[derive(Clone, Debug)]
pub struct SetupExeError {
    pub code: String,
    pub message: String,
}

impl SetupExeError {
    pub fn new(code: &str, message: String) -> Self {
        Self {
            code: code.to_string(),
            message,
        }
    }

    pub fn plain(message: String) -> Self {
        Self {
            code: String::new(),
            message,
        }
    }

    pub fn to_failure_json(&self) -> Value {
        if self.code.is_empty() {
            json!({ "ok": false, "message": self.message })
        } else {
            json!({ "ok": false, "message": self.message, "code": self.code })
        }
    }
}

fn repair_gate() -> &'static Mutex<()> {
    static GATE: OnceLock<Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(()))
}

pub fn exe_path() -> PathBuf {
    uninstall::get_setup_executable()
}

fn meta_path() -> PathBuf {
    PathBuf::from(format!("{}.json", exe_path().to_string_lossy()))
}

#[derive(Clone, Debug)]
pub struct Inspection {
    pub valid: bool,
    pub state: String,
    pub size: u64,
    pub version: String,
    pub verified: bool,
}

pub fn inspect() -> Inspection {
    let exe = exe_path();
    let Ok(meta_fs) = fs::metadata(&exe) else {
        return Inspection {
            valid: false,
            state: "missing".into(),
            size: 0,
            version: String::new(),
            verified: false,
        };
    };
    let size = meta_fs.len();
    if size < MIN_BYTES {
        return Inspection {
            valid: false,
            state: "incomplete".into(),
            size,
            version: String::new(),
            verified: false,
        };
    }
    let mp = meta_path();
    if !mp.is_file() {
        return Inspection {
            valid: false,
            state: "damaged".into(),
            size,
            version: String::new(),
            verified: false,
        };
    }
    let Ok(text) = fs::read_to_string(&mp) else {
        return Inspection {
            valid: false,
            state: "damaged".into(),
            size,
            version: String::new(),
            verified: false,
        };
    };
    let Ok(meta) = serde_json::from_str::<Value>(&text) else {
        return Inspection {
            valid: false,
            state: "damaged".into(),
            size,
            version: String::new(),
            verified: false,
        };
    };
    let meta_size = meta.get("size").and_then(Value::as_u64);
    let hash = meta.get("sha256").and_then(Value::as_str).unwrap_or("");
    let actual_hash = windows_env::sha256_file_hex(&exe).unwrap_or_default();
    if meta_size != Some(size) || hash.is_empty() || !actual_hash.eq_ignore_ascii_case(hash) {
        return Inspection {
            valid: false,
            state: "damaged".into(),
            size,
            version: String::new(),
            verified: false,
        };
    }
    Inspection {
        valid: true,
        state: "ok".into(),
        size,
        version: meta
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        verified: true,
    }
}

pub fn get_status() -> Value {
    let seen = inspect();
    json!({
        "ok": true,
        "valid": seen.valid,
        "state": seen.state,
        "verified": seen.verified,
        "size": seen.size,
        "version": seen.version,
    })
}

fn describe(seen: &Inspection) -> String {
    match seen.state.as_str() {
        "missing" => locales::message("settings.replaykitSSetupFileIsMissing", &[]),
        "incomplete" => locales::message(
            "settings.setupFileIncomplete",
            &[("size", (seen.size / (1024 * 1024)).to_string())],
        ),
        _ => locales::message("settings.setupFileMismatch", &[]),
    }
}

pub fn ensure(allow_download: bool) -> Result<PathBuf, SetupExeError> {
    let seen = inspect();
    if seen.valid {
        return Ok(exe_path());
    }
    if !allow_download {
        return Err(SetupExeError::new(
            "setup-missing",
            format!(
                "{} Use Download again in Settings > Advanced, or run the latest OBSReplayKit.exe from GitHub once.",
                describe(&seen)
            ),
        ));
    }
    repair()?;
    if !inspect().valid {
        return Err(SetupExeError::new(
            "setup-missing",
            locales::message("settings.setupFileStillNotUsable", &[]),
        ));
    }
    Ok(exe_path())
}

fn done_json(message: String) -> Value {
    let mut res = get_status();
    if let Some(obj) = res.as_object_mut() {
        obj.insert("message".into(), Value::String(message));
    }
    res
}

pub fn repair() -> Result<Value, SetupExeError> {
    let _g = repair_gate().lock().unwrap();
    let before = inspect();
    if before.valid {
        return Ok(done_json(locales::message("settings.setupFileAlreadyInPlace", &[])));
    }
    let release = updater::get_latest_release(true).map_err(|e| {
        SetupExeError::new(
            "setup-download-failed",
            locales::message("settings.setupFileGithubUnreachable", &[("error", e.to_string())]),
        )
    })?;

    let mut temp_dir: Option<PathBuf> = None;
    let res = (|| -> Result<(), SetupExeError> {
        updater::set_progress_stage("download");
        let dir = updater::create_update_temp(None).map_err(|e| {
            SetupExeError::new(
                "setup-download-failed",
                locales::message("settings.setupFileDownloadFailedError", &[("error", e)]),
            )
        })?;
        temp_dir = Some(dir.clone());
        let verified = updater::download_verified_installer(&release, &dir, "").map_err(|e| {
            log::write(&format!("setup file repair failed: {e}"));
            SetupExeError::new(
                "setup-download-failed",
                locales::message("settings.setupFileDownloadFailedError", &[("error", e)]),
            )
        })?;
        store(&verified, &release.latest_version)
    })();

    updater::set_progress_stage("");
    if let Some(dir) = temp_dir {
        let _ = fs::remove_dir_all(&dir);
    }
    res?;

    log::write(&format!(
        "setup file downloaded again from release {} and cached at {}",
        release.tag_name,
        exe_path().display()
    ));
    notifications::dismiss_key(NOTICE_KEY);
    notifications::add(
        "info",
        "setup-file-restored",
        &locales::message("update.replaykitSetupFileRestored", &[]),
        &locales::message(
            "update.theSetupFileThatInstallAnd",
            &[("version", release.latest_version.clone())],
        ),
        "",
        None,
    );
    Ok(done_json(locales::message(
        "update.theSetupFileWasDownloadedAgain",
        &[("version", release.latest_version)],
    )))
}

fn store(verified_path: &Path, version: &str) -> Result<(), SetupExeError> {
    let target = exe_path();
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            SetupExeError::new(
                "setup-download-failed",
                locales::message(
                    "settings.setupFileDownloadFailedError",
                    &[("error", e.to_string())],
                ),
            )
        })?;
    }
    let size = fs::metadata(verified_path).map(|m| m.len()).unwrap_or(0);
    let hash = windows_env::sha256_file_hex(verified_path)
        .map(|h| h.to_ascii_uppercase())
        .map_err(|e| {
            SetupExeError::new(
                "setup-download-failed",
                locales::message(
                    "settings.setupFileDownloadFailedError",
                    &[("error", e.to_string())],
                ),
            )
        })?;
    let temp = PathBuf::from(format!("{}.new", target.to_string_lossy()));
    let copy_res = (|| -> Result<(), SetupExeError> {
        fs::copy(verified_path, &temp).map_err(|e| {
            SetupExeError::new(
                "setup-download-failed",
                locales::message(
                    "settings.setupFileDownloadFailedError",
                    &[("error", e.to_string())],
                ),
            )
        })?;
        let copy_size = fs::metadata(&temp).map(|m| m.len()).unwrap_or(0);
        let copy_hash = windows_env::sha256_file_hex(&temp).unwrap_or_default();
        if copy_size != size || !copy_hash.eq_ignore_ascii_case(&hash) {
            return Err(SetupExeError::new(
                "setup-download-failed",
                locales::message(
                    "settings.setupFileDownloadFailedError",
                    &[("error", "the copy of the setup file did not match the download".into())],
                ),
            ));
        }
        swap_in(&temp, &target)
    })();
    let _ = fs::remove_file(&temp);
    copy_res?;

    let meta = json!({
        "sha256": hash,
        "size": size,
        "version": version,
        "cachedAt": Utc::now().to_rfc3339(),
    });
    let mp = meta_path();
    let meta_temp = PathBuf::from(format!("{}.new", mp.to_string_lossy()));
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&meta).unwrap_or_else(|_| "{}".into())
    );
    let _ = fs::write(&meta_temp, body.as_bytes());
    let swap_meta = swap_in(&meta_temp, &mp);
    let _ = fs::remove_file(&meta_temp);
    swap_meta
}

fn swap_in(temp: &Path, target: &Path) -> Result<(), SetupExeError> {
    for attempt in 0..=20 {
        if win32::move_file_replace(temp, target).is_ok() {
            return Ok(());
        }
        if attempt >= 20 {
            return Err(SetupExeError::new(
                "setup-locked",
                locales::message("settings.setupFileInUse", &[]),
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    unreachable!()
}

pub fn check_at_startup() {
    std::thread::spawn(|| {
        let seen = inspect();
        if seen.valid {
            notifications::dismiss_key(NOTICE_KEY);
            return;
        }
        log::write(&format!("setup file check: {}", seen.state));
        let title = if seen.state == "missing" {
            locales::message("update.replaykitSetupFileIsMissing", &[])
        } else {
            locales::message("update.replaykitSetupFileIsDamaged", &[])
        };
        let body = locales::message("update.installAndUninstallInSettingsAdvanced", &[]);
        notifications::add("warn", NOTICE_KEY, &title, &body, "", None);
    });
}
