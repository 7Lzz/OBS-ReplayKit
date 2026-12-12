// obs process management: locate obs64.exe, close running instances, clear crash flags, relaunch
use crate::config;
use crate::detached_spawn;
use crate::error::SetupError;
use crate::prefs;
use crate::setup_locale;
use crate::win32;
use replaykit_shared::values::{
    HELPER_ENDPOINT_HOST, OBS_EXIT_FORCE_WAIT_MS,
    OBS_LAUNCH_ARGUMENTS,
};
use replaykit_shared::windows_env;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM};
use windows::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
};
use windows::core::{BOOL, PCWSTR};

// include the time the helper needs to release its connection and let obs child processes exit
const SETUP_CLOSE_WAIT_MS: u64 = 30_000;
const STILL_ACTIVE: u32 = 259;

// best detected obs executable path, or None.
pub fn find_obs_exe() -> Option<PathBuf> {
    config::find_obs_exe_candidate()
}

// a real OBS core sits under obs_root (bin\64bit\obs64.exe). tells a working install apart from a broken/phantom C:\Program Files\obs-studio that only holds our plugins + stale uninstaller stubs.
pub fn core_installed_at(obs_root: &Path) -> bool {
    !obs_root.as_os_str().is_empty() && config::obs_exe_from_root(obs_root).is_file()
}

// a process the setup closes before it writes: anything run from the obs folder (obs, its browser pages, the role host the helper runs under) or the helper exe itself
pub fn is_owned_image(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    win32::starts_with_dir(path, config::programfiles_obs_dir())
        || win32::eq_path(path, &config::helper_exe())
}

struct OwnedProc {
    pid: u32,
    handle: HANDLE,
}

impl OwnedProc {
    fn has_exited(&self) -> bool {
        let mut code = 0u32;
        if unsafe { GetExitCodeProcess(self.handle, &mut code) }.is_err() {
            return true;
        }
        code != STILL_ACTIVE
    }

    fn kill(&self) -> Result<(), std::io::Error> {
        if self.has_exited() {
            return Ok(());
        }
        unsafe { TerminateProcess(self.handle, 1) }.map_err(|_| std::io::Error::last_os_error())
    }

    fn wait_for_exit(&self, timeout_ms: u32) -> bool {
        if self.has_exited() {
            return true;
        }
        let res = unsafe { WaitForSingleObject(self.handle, timeout_ms) };
        res.0 == 0 || self.has_exited()
    }

    fn close_main_window(&self) -> bool {
        struct Ctx {
            pid: u32,
            posted: bool,
        }
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
            let mut wpid = 0u32;
            unsafe {
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut wpid));
            }
            if wpid == ctx.pid {
                let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, Default::default(), Default::default()) };
                ctx.posted = true;
            }
            BOOL(1)
        }
        let mut ctx = Ctx {
            pid: self.pid,
            posted: false,
        };
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
        }
        ctx.posted
    }
}

impl Drop for OwnedProc {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

fn open_proc(pid: u32) -> Option<OwnedProc> {
    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE;
    let handle = unsafe { OpenProcess(access, false, pid) }.ok()?;
    Some(OwnedProc { pid, handle })
}

fn obs_processes() -> Vec<OwnedProc> {
    let cur_pid = std::process::id();
    let cfg = config::get();
    let helper_name = config::helper_exe()
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("OBSReplayKit.exe")
        .to_string();
    let mut names: Vec<&str> = cfg.obs_processes.iter().map(String::as_str).collect();
    names.push("obs-browser-page.exe");
    names.push(&helper_name);

    let mut out = Vec::new();
    for entry in win32::list_processes_by_names(&names) {
        if entry.pid == cur_pid {
            continue;
        }
        let Some(ref img) = entry.image_path else {
            continue;
        };
        if !is_owned_image(img) {
            continue;
        }
        if let Some(p) = open_proc(entry.pid)
            && !p.has_exited()
        {
            out.push(p);
        }
    }
    out
}

fn any_obs_running() -> bool {
    !obs_processes().is_empty()
}

fn is_installed_core(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && win32::eq_path(path, &config::obs_exe_from_root(config::programfiles_obs_dir()))
}

fn capture_close_target() -> Option<OwnedProc> {
    let cur_sid = win32::process_session_id(std::process::id());
    let installed = config::obs_exe_from_root(config::programfiles_obs_dir());
    let name = installed
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("obs64.exe");
    let mut target: Option<OwnedProc> = None;
    for entry in win32::list_processes_by_names(&[name]) {
        if entry.session_id != cur_sid {
            continue;
        }
        let Some(ref img) = entry.image_path else {
            continue;
        };
        if !is_installed_core(img) {
            continue;
        }
        let Some(p) = open_proc(entry.pid) else {
            continue;
        };
        if p.has_exited() {
            continue;
        }
        if target.is_some() {
            return None;
        }
        target = Some(p);
    }
    target
}

fn wait_for_obs_processes(timeout_ms: u64) -> bool {
    let start = Instant::now();
    while any_obs_running() {
        if start.elapsed().as_millis() as u64 >= timeout_ms {
            return false;
        }
        thread::sleep(Duration::from_millis(250));
    }
    true
}

fn loopback_http(method: &str, path_and_query: &str) -> Result<(u16, String), std::io::Error> {
    let port = replaykit_shared::helper_endpoint::current_port();
    let origin = replaykit_shared::helper_endpoint::origin(port);
    let addr: SocketAddr = format!("{HELPER_ENDPOINT_HOST}:{port}")
        .parse()
        .map_err(std::io::Error::other)?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    // the helper only takes calls that come from its own page
    let req = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: {HELPER_ENDPOINT_HOST}:{port}\r\nOrigin: {origin}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

fn request_graceful_exit() -> Result<bool, SetupError> {
    let Ok((status, body)) = loopback_http("GET", "/exit-obs/safety") else {
        return Ok(false);
    };
    if !(200..300).contains(&status) {
        return Err(SetupError::plain(setup_locale::message(
            "setup.theRunningReplaykitHelperDoesNot",
            &[],
        )));
    }
    let parsed: Value = serde_json::from_str(&body)?;
    if parsed.get("gracefulOnly").and_then(Value::as_bool) != Some(true) {
        return Err(SetupError::plain(setup_locale::message(
            "setup.theRunningReplaykitHelperDoesNot",
            &[],
        )));
    }
    // graceful on older helpers too, which only force a close for reason=update; this one tells the helper that setup owns the fallback
    let Ok((post_status, _)) = loopback_http("POST", "/exit-obs?reason=setup") else {
        return Ok(false);
    };
    Ok((200..300).contains(&post_status))
}

pub fn close_obs(
    mut log: Option<&mut dyn FnMut(&str)>,
    force_close_remaining: bool,
) -> Result<i32, SetupError> {
    if !any_obs_running() {
        return Ok(0);
    }
    let target = if force_close_remaining {
        None
    } else {
        capture_close_target()
    };
    let mut close_requested = match request_graceful_exit() {
        Ok(b) => b,
        Err(e) => {
            if let Some(ref mut l) = log {
                l(&format!("normal OBS shutdown unavailable: {}", e.english()));
            }
            false
        }
    };
    if !close_requested
        && let Some(ref t) = target
        && !t.has_exited()
    {
        close_requested = t.close_main_window();
    }
    if close_requested && wait_for_obs_processes(SETUP_CLOSE_WAIT_MS) {
        return Ok(0);
    }
    if !any_obs_running() {
        return Ok(0);
    }
    let mut killed = 0i32;
    if !force_close_remaining {
        let Some(ref t) = target else {
            return Err(SetupError::plain(setup_locale::message(
                "setup.obsDidNotExitGracefully",
                &[],
            )));
        };
        let gate_name = win32::wide(&windows_env::obs_exit_gate_name(t.pid));
        let gate = unsafe { CreateEventW(None, true, false, PCWSTR(gate_name.as_ptr())) }
            .map_err(|_| SetupError::plain(setup_locale::message("setup.obsDidNotExitGracefully", &[])))?;
        let created = unsafe { GetLastError() } != ERROR_ALREADY_EXISTS;
        if !created {
            unsafe {
                let _ = CloseHandle(gate);
            }
            return Err(SetupError::plain(setup_locale::message(
                "setup.obsDidNotExitGracefully",
                &[],
            )));
        }
        let force_res: Result<(), SetupError> = (|| {
            if !t.has_exited() {
                if let Some(ref mut l) = log {
                    l(&format!(
                        "normal shutdown did not finish; force-closing OBS process pid {}",
                        t.pid
                    ));
                }
                let _ = t.kill();
                if !t.wait_for_exit(OBS_EXIT_FORCE_WAIT_MS as u32) {
                    return Err(SetupError::plain(setup_locale::message(
                        "setup.obsDidNotExitGracefully",
                        &[],
                    )));
                }
                killed = 1;
            }
            Ok(())
        })();
        unsafe {
            let _ = CloseHandle(gate);
        }
        force_res?;
        if wait_for_obs_processes(OBS_EXIT_FORCE_WAIT_MS as u64) {
            return Ok(killed);
        }
        // the verified obs is gone, so what is left is what it left behind: its browser pages, the helper, or a detached streamable transcode poll that the helper resumes at its next start
        if let Some(ref mut l) = log {
            l("OBS exited but some of its processes are still running; stopping them to continue the update");
        }
    } else if let Some(ref mut l) = log {
        l("normal shutdown did not finish; force-closing OBS and its remaining processes to continue installation");
    }

    let processes = obs_processes();
    for p in &processes {
        if p.has_exited() {
            continue;
        }
        match p.kill() {
            Ok(()) => {
                killed += 1;
                if let Some(ref mut l) = log {
                    l(&format!("terminated OBS process pid {}", p.pid));
                }
            }
            Err(e) => {
                if let Some(ref mut l) = log {
                    l(&format!("OBS termination failed: {e}"));
                }
            }
        }
    }
    let start = Instant::now();
    for p in &processes {
        if !p.has_exited() {
            let elapsed = start.elapsed().as_millis() as i64;
            let rem = (OBS_EXIT_FORCE_WAIT_MS as i64 - elapsed).max(0) as u32;
            let _ = p.wait_for_exit(rem);
        }
    }
    drop(processes);
    if any_obs_running() {
        return Err(SetupError::plain(setup_locale::message(
            "setup.obsOrItsHelperBrowserProcesses",
            &[],
        )));
    }
    Ok(killed)
}

// remove safe_mode + .sentinel/* so obs doesnt show its crash-recovery prompt on the next launch.
pub fn cleanup_crash_flags(mut log: Option<&mut dyn FnMut(&str)>) {
    let safe_mode = config::obs_config().join("safe_mode");
    if safe_mode.exists() {
        let ok = if safe_mode.is_dir() {
            fs::remove_dir_all(&safe_mode).is_ok()
        } else {
            fs::remove_file(&safe_mode).is_ok()
        };
        if ok && let Some(ref mut l) = log {
            l("removed safe_mode flag");
        }
    }

    let sentinel = config::obs_config().join(".sentinel");
    if sentinel.is_dir()
        && let Ok(entries) = fs::read_dir(&sentinel)
    {
        let mut cleared = 0usize;
        for entry in entries.flatten() {
            let p = entry.path();
            let ok = if p.is_dir() {
                fs::remove_dir_all(&p).is_ok()
            } else {
                fs::remove_file(&p).is_ok()
            };
            if ok {
                cleared += 1;
            }
        }
        if cleared > 0
            && let Some(ref mut l) = log
        {
            l(&format!("cleared .sentinel ({cleared} item(s))"));
        }
    }
}

// obs started straight from this process keeps its administrator rights; detached, so native plugins cannot write to the console of this exe, and outside its job, so obs outlives it
fn launch_obs_keeping_rights(obs_exe: &Path, mut log: Option<&mut dyn FnMut(&str)>) -> bool {
    if detached_spawn::start(obs_exe, OBS_LAUNCH_ARGUMENTS, false) > 0 {
        return true;
    }
    if let Some(ref mut l) = log {
        l(&format!("failed to launch OBS: {}", obs_exe.display()));
    }
    false
}

// a child of this exe inherits its administrator token and hands it on through every relaunch after it, so obs started here would stay elevated; a missing or unreadable settings file reads as off
fn run_obs_as_admin_enabled() -> bool {
    let path = prefs::runtime_settings_file();
    if !path.is_file() {
        return false;
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return false;
    };
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return false;
    };
    val.get("runObsAsAdmin").and_then(Value::as_bool) == Some(true)
}

// the running shell starts a shortcut at the level of the signed in user and leaves no console to attach to, so obs does not inherit the administrator token of this exe
fn launch_obs_via_shell(obs_exe: &Path, mut log: Option<&mut dyn FnMut(&str)>) -> bool {
    let lnk = windows_env::temp_scratch().join("obs-launch.lnk");
    windows_env::shell_launch_start(obs_exe, OBS_LAUNCH_ARGUMENTS, &lnk, |msg| {
        if let Some(ref mut l) = log {
            l(msg);
        }
    })
}

// the setup, uninstall and update flows all run elevated; obs only keeps those rights when the run as administrator setting asks for them
pub fn launch_obs_at(obs_exe: &Path, mut log: Option<&mut dyn FnMut(&str)>) -> bool {
    if run_obs_as_admin_enabled() {
        if let Some(ref mut l) = log {
            l("the run as administrator setting is on, obs keeps the administrator rights of this process");
        }
        return launch_obs_keeping_rights(obs_exe, log);
    }
    launch_obs_via_shell(obs_exe, log)
}

// launch obs without attaching it to the setup console.
pub fn launch_obs(mut log: Option<&mut dyn FnMut(&str)>) -> bool {
    let Some(obs_exe) = find_obs_exe() else {
        if let Some(ref mut l) = log {
            l("OBS install was not found - install OBS, set OBS_REPLAYKIT_OBS_EXE, or re-run from an active OBS install.");
        }
        return false;
    };
    if let Some(ref mut l) = log {
        l(&format!("starting {}", obs_exe.display()));
    }
    launch_obs_at(&obs_exe, log)
}
