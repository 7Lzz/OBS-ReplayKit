// share window (ReplayKitShare.exe) lifecycle and named pipe client
use crate::audio::audio_apps;
use crate::config;
use crate::locales;
use crate::log;
use crate::shared::windows_env;
use crate::shared_values::{
    DEFAULT_SHARE_WINDOW_KEEP, SHARE_WINDOW_EXE_NAME, SHARE_WINDOW_FOLDER,
    SHARE_WINDOW_PIPE_NAME, SHARE_WINDOW_PROTOCOL_VERSION, SHARE_WINDOW_WINDOW_CLASS,
};
use crate::win32;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, GetLastError,
    HANDLE, HWND, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, FlushFileBuffers, OPEN_EXISTING, ReadFile,
    WriteFile,
};
use windows::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindowThreadProcessId, IsWindow,
};
use windows::core::PCWSTR;


static KNOWN_HWND: AtomicI64 = AtomicI64::new(0);
static KNOWN_PID: AtomicI32 = AtomicI32::new(0);

fn gate() -> &'static Mutex<()> {
    static GATE: OnceLock<Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(()))
}

#[derive(Clone, Debug, Default)]
pub struct ShareWindowInfo {
    pub ok: bool,
    pub protocol: i32,
    pub version: String,
    pub pid: i32,
    pub hwnd: i64,
    pub started: bool,
    pub message: String,
}

pub fn exe_path() -> PathBuf {
    config::get_replaykit_root()
        .join(SHARE_WINDOW_FOLDER)
        .join(SHARE_WINDOW_EXE_NAME)
}

pub fn keep_seconds(settings: Option<&Value>) -> i32 {
    let val = settings
        .and_then(|s| s.get("share_window_keep"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_SHARE_WINDOW_KEEP);
    match val {
        "off" => 0,
        "15m" => 900,
        "1h" => 3600,
        "always" => -1,
        _ => 300,
    }
}

fn fail(message: &str) -> Value {
    json!({ "ok": false, "message": message })
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn connect_overlapped_pipe(pipe_path: &str, connect_ms: u32) -> Result<OwnedHandle, PipeConnectErr> {
    let wide = win32::to_wide(pipe_path);
    let deadline = Instant::now() + Duration::from_millis(connect_ms as u64);
    loop {
        let handle_res = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        match handle_res {
            Ok(h) if h != INVALID_HANDLE_VALUE && !h.is_invalid() => return Ok(OwnedHandle(h)),
            Ok(_) => return Err(PipeConnectErr::Timeout),
            Err(e) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_BUSY {
                    let rem = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
                    if rem == 0 {
                        return Err(PipeConnectErr::Timeout);
                    }
                    let waited = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), rem) };
                    if waited.as_bool() {
                        continue;
                    }
                    return Err(PipeConnectErr::Timeout);
                }
                // ERROR_FILE_NOT_FOUND (2): retry briefly within connect_ms in case the share window is still starting or cycling its pipe
                if err.0 == 2 {
                    let rem = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
                    if rem == 0 {
                        return Err(PipeConnectErr::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis((rem as u64).min(25)));
                    continue;
                }
                return Err(PipeConnectErr::Io(e.to_string()));
            }
        }
    }
}

enum PipeConnectErr {
    Timeout,
    Io(String),
}

fn overlapped_write_all(pipe: HANDLE, event: HANDLE, data: &[u8], timeout_ms: u32) -> Result<(), String> {
    let mut written = 0usize;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    while written < data.len() {
        let rem = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
        if rem == 0 {
            return Err("timeout".into());
        }
        unsafe {
            let _ = ResetEvent(event);
            let mut ov = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };
            let mut n = 0u32;
            if let Err(werr) = WriteFile(pipe, Some(&data[written..]), Some(&mut n), Some(&mut ov)) {
                if GetLastError() == ERROR_IO_PENDING {
                    let w = WaitForSingleObject(event, rem);
                    if w != WAIT_OBJECT_0 {
                        let _ = CancelIo(pipe);
                        let _ = GetOverlappedResult(pipe, &ov, &mut n, true);
                        return Err("timeout".into());
                    }
                    GetOverlappedResult(pipe, &ov, &mut n, false).map_err(|e| e.to_string())?;
                } else {
                    return Err(werr.to_string());
                }
            }
            if n == 0 {
                return Err("eof".into());
            }
            written += n as usize;
        }
    }
    unsafe {
        let _ = FlushFileBuffers(pipe);
    }
    Ok(())
}

fn overlapped_read_line(pipe: HANDLE, event: HANDLE, timeout_ms: u32) -> Result<Option<String>, String> {
    let mut line = Vec::with_capacity(256);
    let mut chunk = [0u8; 512];
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    loop {
        let rem = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
        if rem == 0 {
            return Ok(None);
        }
        let n = unsafe {
            let _ = ResetEvent(event);
            let mut ov = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };
            let mut read = 0u32;
            if let Err(rerr) = ReadFile(pipe, Some(&mut chunk[..]), Some(&mut read), Some(&mut ov)) {
                let err = GetLastError();
                if err == ERROR_IO_PENDING {
                    let w = WaitForSingleObject(event, rem);
                    if w != WAIT_OBJECT_0 {
                        let _ = CancelIo(pipe);
                        let _ = GetOverlappedResult(pipe, &ov, &mut read, true);
                        return Ok(None);
                    }
                    match GetOverlappedResult(pipe, &ov, &mut read, false) {
                        Ok(()) => read as usize,
                        Err(_) => {
                            if !line.is_empty() {
                                break;
                            }
                            return Ok(None);
                        }
                    }
                } else if err.0 == 109 {
                    // ERROR_BROKEN_PIPE
                    if !line.is_empty() {
                        break;
                    }
                    return Ok(None);
                } else {
                    return Err(rerr.to_string());
                }
            } else {
                read as usize
            }
        };
        if n == 0 {
            break;
        }
        if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
            line.extend_from_slice(&chunk[..pos]);
            break;
        }
        line.extend_from_slice(&chunk[..n]);
        if line.len() > 256 * 1024 {
            return Ok(None);
        }
    }
    if line.is_empty() {
        return Ok(None);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

// sends one command line and parses one json line back; ok=false with message when no window answers
pub fn send(command: &str, connect_ms: u32) -> Value {
    let pipe_path = format!(r"\\.\pipe\{SHARE_WINDOW_PIPE_NAME}");
    let pipe = match connect_overlapped_pipe(&pipe_path, connect_ms) {
        Ok(h) => h,
        Err(PipeConnectErr::Timeout) => {
            return fail(&locales::message("screenshare.theShareWindowIsNotRunning", &[]));
        }
        Err(PipeConnectErr::Io(err)) => {
            return fail(&locales::message(
                "screenshare.theConnectionToTheShareWindowFailed",
                &[("error", err.clone())],
            ));
        }
    };

    let event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
        Ok(ev) => OwnedHandle(ev),
        Err(e) => {
            return fail(&locales::message(
                "screenshare.theConnectionToTheShareWindowFailed",
                &[("error", e.to_string())],
            ));
        }
    };

    if command.contains('\r')
        || command.contains('\n')
        || command.len() >= crate::shared_values::SHARE_WINDOW_PIPE_MAX_LINE_BYTES
    {
        return fail(&locales::message("screenshare.theShareWindowDidNotAnswer", &[]));
    }
    let payload = format!("{command}\n");
    if let Err(err) = overlapped_write_all(pipe.0, event.0, payload.as_bytes(), 6000) {
        if err == "timeout" {
            return fail(&locales::message("screenshare.theShareWindowDidNotAnswer", &[]));
        }
        return fail(&locales::message(
            "screenshare.theConnectionToTheShareWindowFailed",
            &[("error", err.clone())],
        ));
    }

    match overlapped_read_line(pipe.0, event.0, 6000) {
        Ok(Some(line)) => match serde_json::from_str::<Value>(&line) {
            Ok(v @ Value::Object(_)) => v,
            _ => fail(&locales::message("screenshare.theShareWindowDidNotAnswer", &[])),
        },
        Ok(None) => fail(&locales::message("screenshare.theShareWindowDidNotAnswer", &[])),
        Err(err) => fail(&locales::message(
            "screenshare.theConnectionToTheShareWindowFailed",
            &[("error", err.clone())],
        )),
    }
}

pub fn hello(connect_ms: u32) -> ShareWindowInfo {
    let reply = send("HELLO", connect_ms);
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return ShareWindowInfo {
            ok: false,
            message: reply
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            ..Default::default()
        };
    }
    let info = ShareWindowInfo {
        ok: true,
        protocol: reply.get("protocol").and_then(Value::as_i64).unwrap_or(0) as i32,
        version: reply.get("version").and_then(Value::as_str).unwrap_or("").to_string(),
        pid: reply.get("pid").and_then(Value::as_i64).unwrap_or(0) as i32,
        hwnd: reply.get("hwnd").and_then(Value::as_i64).unwrap_or(0),
        started: false,
        message: String::new(),
    };
    KNOWN_HWND.store(info.hwnd, Ordering::SeqCst);
    KNOWN_PID.store(info.pid, Ordering::SeqCst);
    info
}

pub fn is_own_window(hwnd_val: i64) -> bool {
    let hwnd = KNOWN_HWND.load(Ordering::SeqCst);
    let pid = KNOWN_PID.load(Ordering::SeqCst);
    if hwnd_val == 0 || hwnd_val != hwnd || pid == 0 {
        return false;
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    unsafe {
        if !IsWindow(Some(hw)).as_bool() {
            return false;
        }
        let mut owner = 0u32;
        GetWindowThreadProcessId(hw, Some(&mut owner));
        if owner != pid as u32 {
            return false;
        }
        let mut buf = [0u16; 128];
        let len = GetClassNameW(hw, &mut buf);
        if len <= 0 {
            return false;
        }
        let cls = String::from_utf16_lossy(&buf[..len as usize]);
        cls == SHARE_WINDOW_WINDOW_CLASS
    }
}

pub fn known_window_alive() -> bool {
    is_own_window(KNOWN_HWND.load(Ordering::SeqCst))
}

pub fn known_pid() -> i32 {
    KNOWN_PID.load(Ordering::SeqCst)
}

// CommandLineToArgvW-compatible quoting matching ShareWindow.Quote
fn quote_arg(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut slashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            for _ in 0..(slashes * 2 + 1) {
                out.push('\\');
            }
        } else {
            for _ in 0..slashes {
                out.push('\\');
            }
        }
        slashes = 0;
        out.push(ch);
    }
    for _ in 0..(slashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn launch(title: &str, keep_secs: i32) -> bool {
    let exe = exe_path();
    let arguments = format!("--title {} --keep {keep_secs}", quote_arg(title));
    if win32::is_admin() {
        log::write("Starting the share window thru the shell, since the helper runs as admin");
        let lnk = windows_env::temp_scratch().join("share-window-launch.lnk");
        return windows_env::shell_launch_start(&exe, &arguments, &lnk, log::write);
    }
    let cmd = format!("{} {arguments}", quote_arg(&exe.to_string_lossy()));
    let pid = win32::spawn_detached(&cmd, exe.parent());
    if pid == 0 {
        log::write("warn: the share window could not be started");
    }
    pid != 0
}

fn running_pids() -> Vec<u32> {
    let exe = exe_path();
    let folder = exe
        .parent()
        .map(|p| format!("{}\\", p.to_string_lossy().trim_end_matches('\\')))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut pids = Vec::new();
    for entry in win32::list_processes() {
        if !entry.exe_name.eq_ignore_ascii_case(SHARE_WINDOW_EXE_NAME) {
            continue;
        }
        if let Some(p) = win32::process_image_path(entry.pid) {
            let full = p.to_string_lossy().to_ascii_lowercase();
            if !folder.is_empty() && full.starts_with(&folder) {
                pids.push(entry.pid);
            }
        }
    }
    pids
}

pub fn any_running() -> bool {
    !running_pids().is_empty()
}

fn quit_locked(wait_ms: u32) -> bool {
    let reply = send("QUIT", 500);
    let asked = reply.get("ok").and_then(Value::as_bool) == Some(true);
    let deadline = Instant::now() + Duration::from_millis(wait_ms as u64);
    for pid in running_pids() {
        let left = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
        if !asked || !win32::wait_for_process_exit(pid, left) {
            let why = if asked {
                " (it did not close in time)"
            } else {
                " (it did not answer)"
            };
            log::write(&format!("Ending share window pid {pid}{why}"));
            win32::force_terminate_and_wait(pid, 2000);
        }
    }
    KNOWN_HWND.store(0, Ordering::SeqCst);
    KNOWN_PID.store(0, Ordering::SeqCst);
    running_pids().is_empty()
}

pub fn quit(wait_ms: u32) -> bool {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    quit_locked(wait_ms)
}

pub fn ensure_running(title: &str, keep_secs: i32) -> ShareWindowInfo {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let mut info = hello(500);
    if info.ok && info.protocol != SHARE_WINDOW_PROTOCOL_VERSION {
        log::write(&format!(
            "Share window {} speaks protocol {}, not {}; starting the current one instead",
            info.version, info.protocol, SHARE_WINDOW_PROTOCOL_VERSION
        ));
        quit_locked(3000);
        info = ShareWindowInfo::default();
    }
    if !info.ok {
        let exe = exe_path();
        if !exe.is_file() {
            let p_str = exe.to_string_lossy().into_owned();
            return ShareWindowInfo {
                ok: false,
                message: locales::message("screenshare.theShareWindowIsMissing", &[("path", p_str.clone())]),
                ..Default::default()
            };
        }
        audio_apps::ensure_desktop_audio_exclusions();
        if !launch(title, keep_secs) {
            return ShareWindowInfo {
                ok: false,
                message: locales::message("screenshare.theShareWindowCouldNotStart", &[]),
                ..Default::default()
            };
        }
        for _ in 0..24 {
            if info.ok {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
            info = hello(250);
        }
        if !info.ok {
            return ShareWindowInfo {
                ok: false,
                message: locales::message("screenshare.theShareWindowCouldNotStart", &[]),
                ..Default::default()
            };
        }
        info.started = true;
        log::write(&format!(
            "Share window {} started: pid {}, hwnd {}",
            info.version, info.pid, info.hwnd
        ));
    } else {
        let _ = send(&format!("TITLE {title}"), 500);
        let _ = send(&format!("KEEP {keep_secs}"), 500);
    }
    info
}


pub fn apply_theme(settings: &Value) {
    let theme = crate::settings::themes::resolve(settings);
    let (bar, text, dark) = (theme.bar_color(), theme.text.clone(), theme.dark);
    let reply = send(
        &format!("THEME {bar} {text} {}", if dark { "1" } else { "0" }),
        500,
    );
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = reply.get("message").and_then(Value::as_str).unwrap_or("");
        log::write(&format!("Share window title bar colours not taken: {msg}"));
    }
}

pub fn hold_for_obs_return(seconds: i32, reason: &str) {
    let flags = crate::discord::get_share_preview_flags_compat();
    if flags.get("enabled").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let reply = send(&format!("HOLD {seconds}"), 500);
    let outcome = if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        "ok"
    } else {
        reply.get("message").and_then(Value::as_str).unwrap_or("")
    };
    log::write(&format!("Share window hold for {reason} ({seconds} s): {outcome}"));
}

pub fn state() -> Value {
    let mut reply = send("STATE", 500);
    if let Some(obj) = reply.as_object_mut() {
        obj.insert(
            "exe".into(),
            Value::String(exe_path().to_string_lossy().into_owned()),
        );
        obj.insert("running".into(), Value::Bool(any_running()));
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_seconds_maps_all_choices() {
        assert_eq!(keep_seconds(Some(&json!({"share_window_keep": "off"}))), 0);
        assert_eq!(keep_seconds(Some(&json!({"share_window_keep": "5m"}))), 300);
        assert_eq!(keep_seconds(Some(&json!({"share_window_keep": "15m"}))), 900);
        assert_eq!(keep_seconds(Some(&json!({"share_window_keep": "1h"}))), 3600);
        assert_eq!(keep_seconds(Some(&json!({"share_window_keep": "always"}))), -1);
        assert_eq!(keep_seconds(None), 300);
    }
}
