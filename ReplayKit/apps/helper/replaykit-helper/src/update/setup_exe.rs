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
use std::time::{Duration, UNIX_EPOCH};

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
struct InspectCache {
    path: PathBuf,
    size: u64,
    modified_ns: u128,
    meta_sha256: String,
    version: String,
    valid: bool,
}

fn inspect_cache() -> &'static Mutex<Option<InspectCache>> {
    static CACHE: OnceLock<Mutex<Option<InspectCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn modified_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn meta_path_for(exe: &Path) -> PathBuf {
    PathBuf::from(format!("{}.json", exe.to_string_lossy()))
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
    inspect_path(&exe_path())
}

pub fn inspect_path(exe: &Path) -> Inspection {
    let Ok(meta_fs) = fs::metadata(exe) else {
        let mut c = inspect_cache().lock().unwrap_or_else(|e| e.into_inner());
        if c.as_ref().is_some_and(|e| e.path == exe) {
            *c = None;
        }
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
    let mtime = modified_ns(&meta_fs);
    let mp = meta_path_for(exe);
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
    let version = meta
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if meta_size != Some(size) || hash.is_empty() {
        return Inspection {
            valid: false,
            state: "damaged".into(),
            size,
            version: String::new(),
            verified: false,
        };
    }
    {
        let c = inspect_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = c.as_ref()
            && entry.path == exe
            && entry.size == size
            && entry.modified_ns == mtime
            && entry.meta_sha256.eq_ignore_ascii_case(hash)
        {
            return if entry.valid {
                Inspection {
                    valid: true,
                    state: "ok".into(),
                    size,
                    version: entry.version.clone(),
                    verified: true,
                }
            } else {
                Inspection {
                    valid: false,
                    state: "damaged".into(),
                    size,
                    version: String::new(),
                    verified: false,
                }
            };
        }
    }
    let actual_hash = windows_env::sha256_file_hex(exe).unwrap_or_default();
    let valid = actual_hash.eq_ignore_ascii_case(hash);
    {
        let mut c = inspect_cache().lock().unwrap_or_else(|e| e.into_inner());
        *c = Some(InspectCache {
            path: exe.to_path_buf(),
            size,
            modified_ns: mtime,
            meta_sha256: hash.to_ascii_uppercase(),
            version: if valid { version.clone() } else { String::new() },
            valid,
        });
    }
    if !valid {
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
        version,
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
            locales::message("settings.setupFileDownloadHint", &[("reason", describe(&seen))]),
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
    let _g = repair_gate().lock().unwrap_or_else(|e| e.into_inner());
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
    swap_meta?;
    if let Ok(target_fs) = fs::metadata(&target) {
        let mut c = inspect_cache().lock().unwrap_or_else(|e| e.into_inner());
        *c = Some(InspectCache {
            path: target,
            size: target_fs.len(),
            modified_ns: modified_ns(&target_fs),
            meta_sha256: hash,
            version: version.to_string(),
            valid: true,
        });
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn inspect_path_caches_sha256_across_unchanged_calls() {
        let dir = std::env::temp_dir().join(format!("rk_setup_exe_test_{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("OBSReplayKit.exe");
        let payload = vec![0x5Au8; (MIN_BYTES as usize).max(8 * 1024 * 1024)];
        fs::write(&exe, &payload).unwrap();
        drop(payload);
        let hash = windows_env::sha256_file_hex(&exe).unwrap().to_ascii_uppercase();
        let size = fs::metadata(&exe).unwrap().len();
        let mp = meta_path_for(&exe);
        fs::write(
            &mp,
            serde_json::to_string(&json!({
                "sha256": hash,
                "size": size,
                "version": "1.5.8",
            }))
            .unwrap(),
        )
        .unwrap();

        let t0 = Instant::now();
        let cold = inspect_path(&exe);
        let cold_elapsed = t0.elapsed();
        assert!(cold.valid);
        assert_eq!(cold.version, "1.5.8");

        let t1 = Instant::now();
        for _ in 0..10 {
            let warm = inspect_path(&exe);
            assert!(warm.valid);
            assert_eq!(warm.version, "1.5.8");
        }
        let warm_elapsed = t1.elapsed();
        eprintln!(
            "[bench] setup_exe::inspect_path cold={:.2}ms warm_10x={:.3}ms",
            cold_elapsed.as_secs_f64() * 1000.0,
            warm_elapsed.as_secs_f64() * 1000.0
        );
        assert!(warm_elapsed < cold_elapsed || warm_elapsed < Duration::from_millis(20));

        // tamper metadata hash -> must invalidate cache and fail
        fs::write(
            &mp,
            serde_json::to_string(&json!({
                "sha256": "0000",
                "size": size,
                "version": "1.5.8",
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(!inspect_path(&exe).valid);

        let _ = fs::remove_dir_all(&dir);
    }
}
