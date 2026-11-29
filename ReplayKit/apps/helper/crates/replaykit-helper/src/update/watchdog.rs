// detached update watchdog (--update-watchdog) verifying installer completion and relaunching OBS on abort
use crate::locales;
use crate::log;
use crate::shared_values::OBS_LAUNCH_ARGUMENTS;
use crate::state::constants;
use crate::update::updater;
use crate::win32;
use chrono::Utc;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, GetLastError};

fn string_arg<'a>(args: &'a [String], name: &str) -> &'a str {
    for i in 0..args.len().saturating_sub(1) {
        if args[i].eq_ignore_ascii_case(name) {
            return &args[i + 1];
        }
    }
    ""
}

fn u32_arg(args: &[String], name: &str) -> u32 {
    string_arg(args, name).parse::<u32>().unwrap_or(0)
}

pub fn run(args: &[String]) -> i32 {
    let launcher_pid = u32_arg(args, "-LauncherPid");
    let pid_file = string_arg(args, "-PidFile");
    let result_path_s = string_arg(args, "-Result");
    let legacy_pid_file = string_arg(args, "-LegacyPidFile");
    let legacy_result_path = string_arg(args, "-LegacyResult");
    let obs_path = string_arg(args, "-ObsPath");
    let target_version = string_arg(args, "-TargetVersion");
    let release_url = string_arg(args, "-ReleaseUrl");
    if launcher_pid == 0 || result_path_s.trim().is_empty() {
        return 1;
    }

    let result_path = Path::new(result_path_s);
    let mut installer_pid = 0u32;
    let handoff = Instant::now() + Duration::from_secs(45);
    while Instant::now() < handoff && !result_path.is_file() {
        installer_pid = read_pid(Path::new(pid_file));
        if installer_pid == 0 {
            installer_pid = read_pid(Path::new(legacy_pid_file));
        }
        if installer_pid > 0 {
            break;
        }
        std::thread::sleep(Duration::from_secs(if is_running(launcher_pid) { 1 } else { 3 }));
    }
    if installer_pid == 0 {
        installer_pid = launcher_pid;
    }

    while !result_path.is_file() && is_running(installer_pid) {
        std::thread::sleep(Duration::from_secs(3));
    }
    if result_path.is_file() {
        return 0;
    }
    if !Path::new(pid_file).is_file()
        && copy_legacy_result(Path::new(legacy_result_path), result_path, target_version, release_url)
    {
        return 0;
    }

    let result = json!({
        "ok": false,
        "stage": "aborted",
        "message": locales::message("update.theInstallerStoppedWithoutConfirmingCompletion", &[]),
        "version": target_version,
        "releaseUrl": release_url,
        "finishedAt": Utc::now().to_rfc3339(),
    });
    if let Err(e) = publish_result(result_path, &result.to_string()) {
        log::write(&format!("Update watchdog could not write result: {e}"));
    }

    let obs = Path::new(obs_path);
    if !is_obs_running() && obs.is_file() {
        if !win32::shell_open(obs_path, Some(OBS_LAUNCH_ARGUMENTS), obs.parent()) {
            log::write(&format!("Update watchdog could not relaunch OBS: {obs_path}"));
        }
    }
    1
}

fn copy_legacy_result(source: &Path, target: &Path, version: &str, release_url: &str) -> bool {
    if source.as_os_str().is_empty() || !source.is_file() {
        return false;
    }
    let Ok(text) = fs::read_to_string(source) else {
        return false;
    };
    let Ok(result) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    if result.get("ok").and_then(Value::as_bool).is_none() {
        return false;
    }
    if result.get("stage").and_then(Value::as_str) == Some("busy") {
        return false;
    }
    let res_ver = result
        .get("version")
        .and_then(Value::as_str)
        .and_then(|v| updater::normalize_version(v).ok());
    let want_ver = updater::normalize_version(version).ok();
    if res_ver != want_ver {
        return false;
    }
    let res_url = result.get("releaseUrl").and_then(Value::as_str).unwrap_or("");
    if !res_url.eq_ignore_ascii_case(release_url) {
        return false;
    }
    publish_result(target, &text).is_ok()
}

fn publish_result(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!(
        "{}.{}",
        path.to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    let res = fs::write(&tmp, text.as_bytes())
        .and_then(|_| fs::rename(&tmp, path))
        .map_err(|e| e.to_string());
    let _ = fs::remove_file(&tmp);
    res
}

pub fn is_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let handle = win32::open_parent_for_sync(pid);
    if handle == 0 {
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let alive = !win32::parent_exited(handle);
    win32::close_handle(handle);
    alive
}

fn is_obs_running() -> bool {
    win32::find_obs_processes()
        .into_iter()
        .any(|(_, p)| !constants::is_role_host(&p))
}

pub fn read_pid(path: &Path) -> u32 {
    if path.as_os_str().is_empty() {
        return 0;
    }
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0)
}
