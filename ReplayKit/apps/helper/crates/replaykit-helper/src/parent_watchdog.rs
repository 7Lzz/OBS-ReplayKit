// tracks the OBS process that spawned this helper so the helper exits once that OBS is gone instead of holding the helper port; pinned by PID and start time so PID reuse cannot fool it
use crate::state::constants;
use crate::win32;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

struct WatchdogState {
    resolved: bool,
    parent_pid: u32,
    parent_name: String,
    parent_start_ft: Option<i64>,
    parent_died: bool,
    parent_handle: isize,
    last_check: Option<Instant>,
}

impl Default for WatchdogState {
    fn default() -> Self {
        Self {
            resolved: false,
            parent_pid: 0,
            parent_name: "(unknown)".into(),
            parent_start_ft: None,
            parent_died: false,
            parent_handle: 0,
            last_check: None,
        }
    }
}

fn wd() -> &'static Mutex<WatchdogState> {
    static WD: OnceLock<Mutex<WatchdogState>> = OnceLock::new();
    WD.get_or_init(|| Mutex::new(WatchdogState::default()))
}

pub fn resolve() {
    let mut g = wd().lock().unwrap();
    if g.resolved {
        return;
    }
    g.resolved = true;

    let my_pid = std::process::id();
    let procs = win32::list_processes();
    let mut parent_pid = 0u32;
    let mut parent_name = String::from("(unknown)");
    for p in &procs {
        if p.pid == my_pid {
            parent_pid = p.parent_pid;
            break;
        }
    }
    if parent_pid == 0 {
        return;
    }
    for p in &procs {
        if p.pid == parent_pid {
            parent_name = p
                .exe_name
                .strip_suffix(".exe")
                .or_else(|| p.exe_name.strip_suffix(".EXE"))
                .unwrap_or(&p.exe_name)
                .to_string();
            break;
        }
    }
    let parent_path = win32::process_image_path(parent_pid);
    let parent_start = win32::process_start_time_filetime(parent_pid);
    let parent_is_role_host = parent_path
        .as_deref()
        .is_some_and(constants::is_role_host);

    if !constants::is_obs_process_name(&parent_name) || parent_is_role_host {
        // watch the real obs process instead of a short-lived launcher or role host
        for (pid, path) in win32::find_obs_processes() {
            if constants::is_role_host(&path) {
                continue;
            }
            g.parent_pid = pid;
            g.parent_name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("obs64")
                .to_string();
            g.parent_start_ft = win32::process_start_time_filetime(pid);
            return;
        }
    }

    g.parent_pid = parent_pid;
    g.parent_name = parent_name;
    g.parent_start_ft = parent_start;
}

pub fn open_handle() {
    let mut g = wd().lock().unwrap();
    if g.parent_pid > 0 && g.parent_handle == 0 {
        g.parent_handle = win32::open_parent_for_sync(g.parent_pid);
    }
}

pub fn check_alive() -> bool {
    let mut g = wd().lock().unwrap();
    if g.parent_handle != 0 && win32::parent_exited(g.parent_handle) {
        g.parent_died = true;
        return false;
    }
    if let Some(last) = g.last_check
        && last.elapsed() < Duration::from_secs(5)
    {
        return true;
    }
    g.last_check = Some(Instant::now());
    if g.parent_pid == 0 {
        return true;
    }
    let pid = g.parent_pid;
    let procs = win32::list_processes();
    let exists = procs.iter().any(|p| p.pid == pid);
    if !exists {
        g.parent_died = true;
        return false;
    }
    if let Some(expected_ft) = g.parent_start_ft
        && let Some(actual_ft) = win32::process_start_time_filetime(pid)
        && actual_ft != expected_ft
    {
        g.parent_died = true;
        return false;
    }
    true
}

pub fn exited_now() -> bool {
    let g = wd().lock().unwrap();
    g.parent_handle != 0 && win32::parent_exited(g.parent_handle)
}

pub fn get_parent_pid() -> u32 {
    resolve();
    wd().lock().unwrap().parent_pid
}

pub fn parent_name() -> String {
    wd().lock().unwrap().parent_name.clone()
}

pub fn parent_died() -> bool {
    wd().lock().unwrap().parent_died
}

pub fn parent_start_ft() -> Option<i64> {
    wd().lock().unwrap().parent_start_ft
}
