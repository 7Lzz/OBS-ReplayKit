// closes OBS for an exit or a restart, runs the detached --restart-obs child that brings it back, and handles the --relaunch-obs mode for elevation
use crate::locales;
use crate::log;
use crate::notifications;
use crate::obs_request;
use crate::pipe_client;
use crate::process_host;
use crate::shared::windows_env;
use crate::shared_values::{OBS_EXIT_FORCE_WAIT_MS, OBS_EXIT_GRACEFUL_WAIT_MS, OBS_LAUNCH_ARGUMENTS};
use crate::state::{constants, state};
use crate::win32;
use chrono::Local;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SYNCHRONIZATION_ACCESS_RIGHTS,
    WaitForSingleObject,
};
use windows::core::PCWSTR;

pub const RESTART_MODE: &str = "--restart-obs";
pub const RELAUNCH_MODE: &str = "--relaunch-obs";
const RELAUNCH_EXIT_WAIT_MS: u32 = 40_000;

fn close_ticket_name(ticket_hex: &str) -> String {
    format!(r"Local\OBSReplayKit-close-ticket-{ticket_hex}")
}

fn close_target_path(pid: u32) -> Option<PathBuf> {
    let path = win32::process_image_path(pid)?;
    let fname = path.file_name().and_then(|s| s.to_str())?;
    if !constants::is_obs_process_name(fname) || constants::is_role_host(&path) {
        return None;
    }
    Some(path)
}

fn filetime_to_system_time(ft: i64) -> Option<SystemTime> {
    // filetime is 100ns ticks since 1601-01-01; unix epoch is 11644473600 seconds later
    const EPOCH_DIFF_100NS: i64 = 116_444_736_000_000_000;
    if ft < EPOCH_DIFF_100NS {
        return None;
    }
    let delta = (ft - EPOCH_DIFF_100NS) as u64;
    let secs = delta / 10_000_000;
    let nanos = ((delta % 10_000_000) * 100) as u32;
    Some(UNIX_EPOCH + Duration::new(secs, nanos))
}

pub struct CloseRequest {
    gate: HANDLE,
    ticket_handle: HANDLE,
    ticket_hex: String,
    window: isize,
    pid: u32,
    started_ft: i64,
}

impl CloseRequest {
    pub fn begin() -> Result<Self, String> {
        let not_found = locales::message("common.couldNotLocateObsExecutablePath", &[]);
        let window = win32::obs_main_window();
        let pid = win32::window_owner_pid(window);
        if pid == 0 || close_target_path(pid).is_none() {
            return Err(not_found);
        }
        let Some(started_ft) = win32::process_start_time_filetime(pid) else {
            return Err(not_found);
        };
        let gate_name = win32::to_wide(&windows_env::obs_exit_gate_name(pid));
        let gate = unsafe { CreateEventW(None, true, false, PCWSTR(gate_name.as_ptr())) }
            .map_err(|_| not_found.clone())?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(gate);
            }
            return Err(locales::message("helper.obsIsClosing", &[]));
        }
        let ticket_hex = uuid::Uuid::new_v4().simple().to_string();
        let ticket_name = win32::to_wide(&close_ticket_name(&ticket_hex));
        let ticket_handle = match unsafe { CreateEventW(None, false, true, PCWSTR(ticket_name.as_ptr())) } {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(gate);
                }
                return Err(not_found);
            }
        };
        Ok(Self {
            gate,
            ticket_handle,
            ticket_hex,
            window,
            pid,
            started_ft,
        })
    }

    pub fn run(&self, reason: &str, restart: bool, notify: bool) {
        prepare_close(reason);
        let closed = if restart {
            self.restart_detached()
        } else {
            self.close_original()
        };
        if closed {
            state().shutdown.store(true, Ordering::Relaxed);
            return;
        }
        report_close_failure(reason, notify);
    }

    fn close_original(&self) -> bool {
        matches_target(self.pid, self.window, self.started_ft) && close_and_wait(self.pid, self.window)
    }

    fn restart_detached(&self) -> bool {
        let pid_s = self.pid.to_string();
        let win_s = (self.window as i64).to_string();
        let start_s = self.started_ft.to_string();
        let cmd = process_host::command_line(&[
            RESTART_MODE,
            "-ObsPid",
            &pid_s,
            "-ObsWindow",
            &win_s,
            "-ObsStarted",
            &start_s,
            "-CloseTicket",
            &self.ticket_hex,
        ]);
        win32::run_detached(&cmd, Some(&constants::helper_root())) == Some(0)
    }
}

impl Drop for CloseRequest {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.ticket_handle);
            let _ = CloseHandle(self.gate);
        }
    }
}

fn prepare_close(reason: &str) {
    crate::hooks::share_window_hold_for_obs_return(600, reason);
    std::thread::sleep(Duration::from_millis(300));
    if !pipe_client::send_allow_close_and_wait(1000) {
        log::write(&format!("{reason}: native plugin did not acknowledge ALLOWCLOSE."));
    }
    obs_request::mark_obs_closing();
}

fn report_close_failure(reason: &str, notify: bool) {
    obs_request::allow_requests();
    let msg = locales::message("helper.obsDidNotCloseSafelyReplaykit", &[]);
    log::write(&format!("{reason}: {msg}"));
    if notify {
        notifications::add(
            "warning",
            "obs-close-timeout",
            &locales::message("helper.obsCouldNotCloseSafely", &[]),
            &msg,
            "",
            None,
        );
    }
}

fn matches_target(pid: u32, window: isize, started_ft: i64) -> bool {
    win32::process_start_time_filetime(pid) == Some(started_ft) && win32::window_owner_pid(window) == pid
}

fn close_and_wait(pid: u32, window: isize) -> bool {
    win32::close_obs_window(window, pid) && win32::wait_for_process_exit(pid, OBS_EXIT_GRACEFUL_WAIT_MS as u32)
}

pub fn run_restart(pid_text: &str, window_text: &str, started_text: &str, ticket_text: &str) -> i32 {
    let Ok(pid) = pid_text.parse::<u32>() else { return 3; };
    let Ok(window_val) = window_text.parse::<i64>() else { return 3; };
    let Ok(started_ft) = started_text.parse::<i64>() else { return 3; };
    if pid == 0 || window_val == 0 || started_ft <= 0 || ticket_text.len() != 32 || !ticket_text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return 3;
    }

    let gate_w = win32::to_wide(&windows_env::obs_exit_gate_name(pid));
    let Ok(gate) = (unsafe { OpenEventW(SYNCHRONIZATION_ACCESS_RIGHTS(0x00100000), false, PCWSTR(gate_w.as_ptr())) }) else {
        log_restart_stopped("OBS close gate could not be opened.");
        return 3;
    };
    let ticket_w = win32::to_wide(&close_ticket_name(ticket_text));
    let Ok(ticket_h) = (unsafe { OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZATION_ACCESS_RIGHTS(0x00100000), false, PCWSTR(ticket_w.as_ptr())) }) else {
        unsafe { let _ = CloseHandle(gate); }
        log_restart_stopped("OBS close ticket could not be opened.");
        return 3;
    };
    let claimed = unsafe { WaitForSingleObject(ticket_h, 0).0 == 0 };
    if !claimed {
        unsafe {
            let _ = CloseHandle(ticket_h);
            let _ = CloseHandle(gate);
        }
        return 3;
    }
    let Some(_op_guard) = windows_env::try_take_obs_operation(0) else {
        unsafe {
            let _ = CloseHandle(ticket_h);
            let _ = CloseHandle(gate);
        }
        log_restart_stopped("ReplayKit is already changing the OBS installation.");
        return 3;
    };

    let window = window_val as isize;
    let code = if let Some(path) = close_target_path(pid)
        && matches_target(pid, window, started_ft)
    {
        if !close_and_wait(pid, window) {
            // re-verify the process identity before forcing termination to prevent PID-reuse kills
            if !matches_target(pid, window, started_ft) {
                if win32::wait_for_process_exit(pid, 0) {
                    if relaunch(&path, filetime_to_system_time(started_ft)) {
                        0
                    } else {
                        log_restart_stopped(&format!("OBS could not be started from '{}'.", path.display()));
                        2
                    }
                } else {
                    log_restart_stopped("OBS PID no longer matched the original process.");
                    3
                }
            } else {
                log::write(&format!(
                    "OBS did not close normally. Forcing exit for the requested restart (PID {pid})."
                ));
                if !win32::force_terminate_and_wait(pid, OBS_EXIT_FORCE_WAIT_MS as u32) {
                    log_restart_stopped("OBS did not exit after forced termination.");
                    3
                } else if relaunch(&path, filetime_to_system_time(started_ft)) {
                    0
                } else {
                    log_restart_stopped(&format!("OBS could not be started from '{}'.", path.display()));
                    2
                }
            }
        } else if relaunch(&path, filetime_to_system_time(started_ft)) {
            0
        } else {
            log_restart_stopped(&format!("OBS could not be started from '{}'.", path.display()));
            2
        }
    } else {
        log_restart_stopped("OBS did not exit safely.");
        3
    };

    unsafe {
        let _ = CloseHandle(ticket_h);
        let _ = CloseHandle(gate);
    }
    code
}

pub fn run_relauncher(obs_path: &str, obs_pid_text: &str) -> i32 {
    let Ok(obs_pid) = obs_pid_text.parse::<u32>() else {
        log_restart_stopped("OBS did not exit safely.");
        return 3;
    };
    if obs_pid == 0 {
        log_restart_stopped("OBS did not exit safely.");
        return 3;
    }
    let started_utc = win32::process_start_time_filetime(obs_pid).and_then(filetime_to_system_time);
    if !win32::wait_for_process_exit(obs_pid, RELAUNCH_EXIT_WAIT_MS) {
        log_restart_stopped("OBS did not exit safely.");
        return 3;
    }
    if relaunch(Path::new(obs_path), started_utc) {
        0
    } else {
        log_restart_stopped(&format!("OBS could not be started from '{obs_path}'."));
        2
    }
}

// written whether or not logging is on, since nothing else records why a restart left OBS closed
fn log_restart_stopped(why: &str) {
    let line = format!("[{}] Restart stopped: {why}", Local::now().format("%Y-%m-%dT%H:%M:%S"));
    log::append_capped(&constants::log_dir().join("restart_obs.log"), &line);
}

// what has to happen between the exit of OBS and its next start: the crash marker of an OBS that was force-stopped goes, and the scene and theme edits staged for after its exit-save are put in place
pub fn relaunch(obs_path: &Path, closed_obs_started_utc: Option<SystemTime>) -> bool {
    clear_crash_sentinel();
    apply_pending_overlay_scene(closed_obs_started_utc);
    crate::hooks::apply_pending_theme();
    if obs_path.as_os_str().is_empty() || !obs_path.is_file() {
        log::write(&format!("Relaunch: OBS not found at '{}'", obs_path.display()));
        return false;
    }
    log::write(&format!("Relaunch: launching {}", obs_path.display()));
    // through the shell, which hands OBS none of the handles of this short-lived process; OBS keeps the rights this process has
    win32::shell_open(
        &obs_path.to_string_lossy(),
        Some(OBS_LAUNCH_ARGUMENTS),
        obs_path.parent(),
    )
}

// OBS writes a run_<uuid> file under %APPDATA%\obs-studio\.sentinel on launch and deletes every lingering one during its own shutdown handler on a clean exit -- a killed/crashed OBS never reaches that code, so the leftover file is what makes the next launch show the "crash detected" prompt
pub fn clear_crash_sentinel() {
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    if appdata.is_empty() {
        return;
    }
    let dir = PathBuf::from(appdata).join("obs-studio").join(".sentinel");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("run_") {
            continue;
        }
        match std::fs::remove_file(e.path()) {
            Ok(()) => log::write(&format!("Clear-ObsCrashSentinel: removed {name}")),
            Err(err) => log::write(&format!("Clear-ObsCrashSentinel: could not remove {name}: {err}")),
        }
    }
}

// move any scene staged for restart onto the real scene collection once OBS is gone so its exit-save cannot overwrite it; a scene staged before the closing OBS started is dropped, and with no start time known it is left for a later restart
fn apply_pending_overlay_scene(closed_obs_started_utc: Option<SystemTime>) {
    let scenes_dir = constants::obs_scenes_dir();
    let Ok(entries) = std::fs::read_dir(&scenes_dir) else {
        return;
    };
    let suffix = format!(".json{}", constants::PENDING_SCENE_SUFFIX);
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if !name.to_ascii_lowercase().ends_with(&suffix) {
            continue;
        }
        let target_str = &path.to_string_lossy();
        let target = PathBuf::from(&target_str[..target_str.len() - constants::PENDING_SCENE_SUFFIX.len()]);
        let Some(started) = closed_obs_started_utc else {
            log::write(&format!(
                "ApplyPendingOverlayScene: left {name}, the start of the closing OBS is not known"
            ));
            continue;
        };
        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if let Some(mt) = mtime
            && mt < started
        {
            let _ = std::fs::remove_file(&path);
            log::write(&format!(
                "ApplyPendingOverlayScene: dropped {name}, staged before the closing OBS started"
            ));
            continue;
        }
        match win32::move_file_replace(&path, &target) {
            Ok(()) => log::write(&format!(
                "ApplyPendingOverlayScene: applied {}",
                target.file_name().and_then(|s| s.to_str()).unwrap_or("")
            )),
            Err(err) => log::write(&format!(
                "ApplyPendingOverlayScene: could not apply {}: {err}",
                target.file_name().and_then(|s| s.to_str()).unwrap_or("")
            )),
        }
    }
}
