// client half of the IPC named pipe (\\.\pipe\OBSReplayKitIpc) with the native plugin (core/ipc_pipe.cpp), which is the server because it outlives helper hot-swaps; newline-delimited UTF-8 text, one message per line
use crate::log;
use crate::shared::language_match;
use crate::shared_values::{IPC_PIPE_MAX_LINE_BYTES, IPC_PIPE_NAME};
use crate::state::{constants, state};
use crate::win32;
use serde_json::json;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_MORE_DATA, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows::core::PCWSTR;

// the plugin drops the whole connection on a line past this many UTF-8 bytes, which cut every message after it until the reconnect, so such a line is refused here instead
pub const MAX_LINE_BYTES: usize = IPC_PIPE_MAX_LINE_BYTES as usize;

// the pipe is opened for overlapped i/o, since a read waiting on a handle opened for synchronous i/o holds back every write on it until the plugin next sends something
struct PipeHandle(HANDLE);

unsafe impl Send for PipeHandle {}
unsafe impl Sync for PipeHandle {}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

impl PipeHandle {
    fn transfer(&self, write: bool, buf: *mut u8, len: u32) -> io::Result<usize> {
        const WRITE_TIMEOUT_MS: u32 = 5000;
        unsafe {
            let event = CreateEventW(None, true, false, None).map_err(io::Error::other)?;
            let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
            let started = if write {
                WriteFile(self.0, Some(std::slice::from_raw_parts(buf, len as usize)), None, Some(&mut ov))
            } else {
                ReadFile(self.0, Some(std::slice::from_raw_parts_mut(buf, len as usize)), None, Some(&mut ov))
            };
            let mut done = 0u32;
            let result = match started {
                Ok(()) => GetOverlappedResult(self.0, &ov, &mut done, false),
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    if write {
                        let w = WaitForSingleObject(event, WRITE_TIMEOUT_MS);
                        if w != WAIT_OBJECT_0 {
                            let _ = CancelIoEx(self.0, Some(&ov));
                            let _ = GetOverlappedResult(self.0, &ov, &mut done, true);
                            let _ = CloseHandle(event);
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "IPC pipe write timed out",
                            ));
                        }
                        GetOverlappedResult(self.0, &ov, &mut done, false)
                    } else {
                        GetOverlappedResult(self.0, &ov, &mut done, true)
                    }
                }
                Err(e) => Err(e),
            };
            let _ = CloseHandle(event);
            match result {
                Ok(()) => Ok(done as usize),
                Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => Ok(done as usize),
                Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => Ok(0),
                Err(e) => Err(io::Error::other(e)),
            }
        }
    }
}

struct PipeReader(Arc<PipeHandle>);

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0.transfer(false, buf.as_mut_ptr(), buf.len().min(u32::MAX as usize) as u32)
    }
}

pub struct PipeWriter(Arc<PipeHandle>);

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.0.transfer(true, buf.as_ptr() as *mut u8, buf.len().min(u32::MAX as usize) as u32)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the plugin closed the pipe"));
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Signal {
    lock: Mutex<Option<bool>>,
    cv: Condvar,
}

impl Signal {
    fn new() -> Self {
        Self {
            lock: Mutex::new(None),
            cv: Condvar::new(),
        }
    }
    fn reset(&self) {
        *self.lock.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    fn set(&self) {
        *self.lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(true);
        self.cv.notify_all();
    }
    fn fail(&self) {
        let mut g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            *g = Some(false);
            self.cv.notify_all();
        }
    }
    fn wait_ms(&self, timeout_ms: u64) -> bool {
        let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = *guard {
            return v;
        }
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, Duration::from_millis(timeout_ms), |v| v.is_none())
            .unwrap();
        guard.unwrap_or(false)
    }
}

struct PendingBool {
    lock: Mutex<Option<bool>>,
    cv: Condvar,
}

impl PendingBool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            lock: Mutex::new(None),
            cv: Condvar::new(),
        })
    }
    fn resolve(&self, val: bool) {
        let mut g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            *g = Some(val);
            self.cv.notify_all();
        }
    }
    fn wait_ms(&self, timeout_ms: u64) -> Option<bool> {
        let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = *guard {
            return Some(v);
        }
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, Duration::from_millis(timeout_ms), |v| v.is_none())
            .unwrap();
        *guard
    }
}

struct PipeGlobals {
    started: AtomicBool,
    stop: AtomicBool,
    capture_peer: AtomicBool,
    setup_wizard_kicked: AtomicBool,
    // handle storage is kept separate from write serialization so stop() can always CancelIoEx without blocking on an in-flight write
    active_handle: Mutex<Option<Arc<PipeHandle>>>,
    write_lock: Mutex<()>,
    obs_locale: Mutex<Option<String>>,
    allow_close_ack: Signal,
    allow_close_lock: Mutex<()>,
    outputs_released_ack: Signal,
    release_outputs_lock: Mutex<()>,
    share_card_ack: Signal,
    share_card_lock: Mutex<()>,
    share_card_result: AtomicI32,
    done_popup_acks: Mutex<HashMap<String, Arc<PendingBool>>>,
    config_replies: Mutex<HashMap<String, Arc<PendingBool>>>,
}

fn pg() -> &'static PipeGlobals {
    static PG: OnceLock<PipeGlobals> = OnceLock::new();
    PG.get_or_init(|| PipeGlobals {
        started: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        capture_peer: AtomicBool::new(false),
        setup_wizard_kicked: AtomicBool::new(false),
        active_handle: Mutex::new(None),
        write_lock: Mutex::new(()),
        obs_locale: Mutex::new(None),
        allow_close_ack: Signal::new(),
        allow_close_lock: Mutex::new(()),
        outputs_released_ack: Signal::new(),
        release_outputs_lock: Mutex::new(()),
        share_card_ack: Signal::new(),
        share_card_lock: Mutex::new(()),
        share_card_result: AtomicI32::new(0),
        done_popup_acks: Mutex::new(HashMap::new()),
        config_replies: Mutex::new(HashMap::new()),
    })
}

fn fail_pending_waiters() {
    pg().allow_close_ack.fail();
    pg().outputs_released_ack.fail();
    pg().share_card_ack.fail();
    let done_waiters: Vec<Arc<PendingBool>> = pg()
        .done_popup_acks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    for w in done_waiters {
        w.resolve(false);
    }
    let cfg_waiters: Vec<Arc<PendingBool>> = pg()
        .config_replies
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    for w in cfg_waiters {
        w.resolve(false);
    }
}

pub fn capture_peer() -> bool {
    pg().capture_peer.load(Ordering::Relaxed)
}

// the language OBS started in, as the plugin says on connecting; None while no plugin is connected
pub fn obs_locale() -> Option<String> {
    pg().obs_locale.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn start() {
    if pg().started.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("ipc-pipe-client".into())
        .spawn(run_loop);
}

pub fn stop() {
    pg().stop.store(true, Ordering::Relaxed);
    let old = pg().active_handle.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(h) = old {
        unsafe {
            let _ = CancelIoEx(h.0, None);
        }
    }
    fail_pending_waiters();
}

fn connect_pipe(pipe_path: &str, timeout_ms: u32) -> Option<Arc<PipeHandle>> {
    let wide = win32::to_wide(pipe_path);
    unsafe {
        let _ = WaitNamedPipeW(PCWSTR(wide.as_ptr()), timeout_ms);
        let handle = CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            None,
        )
        .ok()?;
        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            return None;
        }
        Some(Arc::new(PipeHandle(handle)))
    }
}

fn run_loop() {
    let pipe_path = format!(r"\\.\pipe\{IPC_PIPE_NAME}");
    while !pg().stop.load(Ordering::Relaxed) && !state().is_shutdown() {
        if let Some(pipe) = connect_pipe(&pipe_path, 2000) {
            let mut is_capture_peer = false;
            // only OBS itself may send capture evidence; a check that cannot be made leaves tagging off and the rest of the pipe working
            unsafe {
                let mut server_pid = 0u32;
                if GetNamedPipeServerProcessId(pipe.0, &mut server_pid).is_ok()
                    && let Some(owner_path) = win32::process_image_path(server_pid)
                {
                    let obs_path = constants::resolve_obs_exe();
                    is_capture_peer = obs_path.as_deref().is_some_and(|op| {
                        owner_path
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&op.to_string_lossy())
                    });
                    if !is_capture_peer {
                        log::write(&format!(
                            "Capture tagging off: the pipe is owned by {}, not {}",
                            owner_path.display(),
                            obs_path.map(|p| p.display().to_string()).unwrap_or_default()
                        ));
                    }
                } else {
                    log::write("Capture tagging off: the pipe owner could not be checked");
                }
            }
            pg().capture_peer.store(is_capture_peer, Ordering::Relaxed);

            {
                *pg().active_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(pipe.clone());
                state().ipc_connected.store(true, Ordering::Relaxed);
                log::write("IPC pipe connected to the native plugin.");

                // sync the appearance-tab icon + recording-dot toggle + branded fallback to a plugin that may have just (re)loaded
                crate::hooks::on_pipe_connected();
                // the plugin reads settings and the unread count only when told
                send_poll_settings();
                send_notifications_changed();

                // first connect of this helper: run the update check, then open the first-run wizard if nothing is waiting to install; off the pipe thread so this loop gets to its read immediately
                if !pg().setup_wizard_kicked.swap(true, Ordering::SeqCst) {
                    std::thread::spawn(crate::hooks::kick_first_run_flow);
                }

                let mut reader = BufReader::new(PipeReader(pipe.clone()));
                let mut line = String::new();
                loop {
                    if pg().stop.load(Ordering::Relaxed) {
                        break;
                    }
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => dispatch(line.trim()),
                    }
                }
            }

            pg().capture_peer.store(false, Ordering::Relaxed);
            *pg().obs_locale.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *pg().active_handle.lock().unwrap_or_else(|e| e.into_inner()) = None;
            state().ipc_connected.store(false, Ordering::Relaxed);
            fail_pending_waiters();
            crate::hooks::on_pipe_disconnected();
        }
        if !pg().stop.load(Ordering::Relaxed) && !state().is_shutdown() {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

fn dispatch(line: &str) {
    if line.is_empty() {
        return;
    }
    let (verb, payload) = match line.find(' ') {
        Some(idx) => (&line[..idx], &line[idx + 1..]),
        None => (line, ""),
    };
    let peer = capture_peer();
    match verb {
        "CAPTURE" if peer => crate::hooks::clip_games_observe(payload),
        "CAPTUREFILE" if peer => crate::hooks::clip_games_native_file(payload),
        "CAPTURESAVE" if peer => crate::hooks::clip_games_bind_save(payload),
        "MAINWIN" => {
            if let Ok(hwnd) = payload.trim().parse::<i64>() {
                state().obs_main_window_hwnd.store(hwnd, Ordering::Relaxed);
            }
            crate::hooks::discord_projector_start_at_startup();
        }
        "DONEPOPUP_ACK" if peer => {
            let mut parts = payload.split(' ');
            if let (Some(id), Some(ok), None) = (parts.next(), parts.next(), parts.next())
                && let Some(p) = pg().done_popup_acks.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned()
            {
                p.resolve(ok == "1");
            }
        }
        "ALLOWCLOSE_ACK" => pg().allow_close_ack.set(),
        "RELEASEOUTPUTS_ACK" => pg().outputs_released_ack.set(),
        "LOCALE" => {
            let val = if language_match::is_code(payload) {
                Some(payload.to_string())
            } else {
                None
            };
            *pg().obs_locale.lock().unwrap_or_else(|e| e.into_inner()) = val;
        }
        "CONFIG_ACK" if peer => {
            if payload.len() == 34
                && payload.as_bytes()[32] == b' '
                && matches!(payload.as_bytes()[33], b'0' | b'1')
            {
                let id = &payload[..32];
                if let Some(p) = pg().config_replies.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned() {
                    p.resolve(payload.as_bytes()[33] == b'1');
                }
            }
        }
        "SHARECARD_ACK" => {
            pg().share_card_result
                .store(if payload.trim() == "1" { 1 } else { 0 }, Ordering::Relaxed);
            pg().share_card_ack.set();
        }
        _ => {}
    }
}

pub fn try_write(line: &str) -> bool {
    let bytes = line.len();
    if bytes > MAX_LINE_BYTES {
        log::write(&format!(
            "IPC: a {bytes} byte message was not sent, the plugin takes at most {MAX_LINE_BYTES}"
        ));
        return false;
    }
    let handle = pg().active_handle.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(h) = handle else {
        return false;
    };
    let _write_guard = pg().write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = PipeWriter(h);
    let mut payload = String::with_capacity(bytes + 1);
    payload.push_str(line);
    payload.push('\n');
    w.write_all(payload.as_bytes()).is_ok() && w.flush().is_ok()
}

pub fn render_share_card_and_wait(request_json: &str, timeout_ms: u64) -> bool {
    let _g = pg().share_card_lock.lock().unwrap_or_else(|e| e.into_inner());
    pg().share_card_ack.reset();
    pg().share_card_result.store(0, Ordering::Relaxed);
    if !try_write(&format!("SHARECARD {request_json}")) {
        return false;
    }
    if !pg().share_card_ack.wait_ms(timeout_ms) {
        log::write(&format!("SHARECARD: no answer from the plugin in {timeout_ms} ms"));
        return false;
    }
    pg().share_card_result.load(Ordering::Relaxed) == 1
}

pub fn apply_obs_config(command: &str, value: &str, timeout_ms: u64) -> bool {
    if !capture_peer() {
        return false;
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let reply = PendingBool::new();
    pg().config_replies.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), reply.clone());
    let sent = try_write(&format!("{command} {id} {value}"));
    let result = if sent {
        match reply.wait_ms(timeout_ms) {
            Some(v) => v,
            None => {
                log::write(&format!("{command}: no answer from the plugin in {timeout_ms} ms"));
                false
            }
        }
    } else {
        false
    };
    pg().config_replies.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    result
}

// tells the plugin's close-to-tray filter the next OBS WM_CLOSE is a real restart/exit; waits for the ack so the close can't beat the message
pub fn send_allow_close_and_wait(timeout_ms: u64) -> bool {
    let _g = pg().allow_close_lock.lock().unwrap_or_else(|e| e.into_inner());
    pg().allow_close_ack.reset();
    if !try_write("ALLOWCLOSE") {
        return false;
    }
    pg().allow_close_ack.wait_ms(timeout_ms)
}

// OBS refuses to start an output, without an error, while its settings dialog exists, and the plugin keeps that dialog parked after the OBS settings view is left; this has the plugin drop a parked one and waits until OBS takes outputs again
pub fn release_obs_outputs_and_wait(timeout_ms: u64) -> bool {
    let _g = pg().release_outputs_lock.lock().unwrap_or_else(|e| e.into_inner());
    pg().outputs_released_ack.reset();
    if !try_write("RELEASEOUTPUTS") {
        return false;
    }
    let acked = pg().outputs_released_ack.wait_ms(timeout_ms);
    if !acked {
        log::write(&format!("RELEASEOUTPUTS: no answer from the plugin in {timeout_ms} ms"));
    }
    acked
}

pub fn send_open_clips() { try_write("OPENCLIPS"); }
pub fn send_shell_resize(edge: &str) -> bool { try_write(&format!("SHELLRESIZE {edge}")) }
pub fn send_open_settings(page: &str) {
    if page.is_empty() { try_write("OPENSETTINGS"); }
    else { try_write(&format!("OPENSETTINGS {page}")); }
}
pub fn send_open_storage() { try_write("OPENSTORAGE"); }
pub fn send_close_storage() { try_write("CLOSESTORAGE"); }
pub fn send_open_obs_settings() { try_write("OPENOBSSETTINGS"); }
pub fn send_sdk(id: i32, command: &str, args_json: &str) -> bool {
    try_write(&format!("SDK {id} {command} {args_json}"))
}
pub fn send_obs_request(id: &str, request_type: &str, request_json: &str) -> bool {
    try_write(&format!("OBSREQ {id} {request_type} {request_json}"))
}
pub fn send_obs_menu(index: i32) {
    if (0..20).contains(&index) { try_write(&format!("OBSMENU {index}")); }
}
pub fn send_clip_buffer(st: &str) -> bool {
    matches!(st, "on" | "off" | "toggle") && try_write(&format!("CLIPBUFFER {st}"))
}
pub fn send_clip_save() -> bool { try_write("CLIPSAVE") }
pub fn send_account_changed() { try_write("ACCOUNT"); }
pub fn send_capture_name(at: i64, session: &str, buffer: i64, start: i64, seconds: i32, name: &str) -> bool {
    let payload = json!({
        "at": at, "session": session, "buffer": buffer, "start": start, "seconds": seconds, "name": name
    });
    try_write(&format!("CAPTURENAME {payload}"))
}
pub fn send_quick_action(view: &str, id: &str) -> bool { try_write(&format!("QUICKACTION {view} {id}")) }
pub fn send_share_audio_hold(held: bool) -> bool {
    try_write(if held { "SHAREAUDIOHOLD 1" } else { "SHAREAUDIOHOLD 0" })
}
pub fn send_group_input_overlay() { try_write("GROUPINPUTOVERLAY"); }
pub fn send_open_setup() { try_write("OPENSETUP"); }
pub fn send_set_icon(icon_path: &str) {
    let arg = if icon_path.is_empty() { "-" } else { icon_path };
    try_write(&format!("SETICON {arg}"));
}
pub fn send_set_icon_dot(on: bool) {
    try_write(if on { "SETICONDOT 1" } else { "SETICONDOT 0" });
}
pub fn send_rk_icon(ico_path: &str) {
    if !ico_path.is_empty() { try_write(&format!("RKICON {ico_path}")); }
}
pub fn send_clips_fullscreen(active: bool) {
    try_write(if active { "CLIPSFULLSCREEN 1" } else { "CLIPSFULLSCREEN 0" });
}
pub fn send_close_view(view: &str) {
    if !view.is_empty() { try_write(&format!("CLOSEVIEW {view}")); }
}
pub fn send_view_shown(view: &str) {
    if !view.is_empty() { try_write(&format!("VIEWSHOWN {view}")); }
}
pub fn send_shell_nav(direction: &str) {
    if matches!(direction, "back" | "forward") { try_write(&format!("SHELLNAV {direction}")); }
}
pub fn send_notification_reader(id: &str) -> bool { try_write(&format!("NOTIFYREADER {id}")) }
pub fn send_notification_reader_close() { try_write("NOTIFYREADERCLOSE"); }
pub fn send_done_popup(id: &str) -> bool {
    if !capture_peer() {
        return false;
    }
    let pending = PendingBool::new();
    pg().done_popup_acks.lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_string(), pending.clone());
    let ok = try_write(&format!("DONEPOPUP {id}")) && pending.wait_ms(1500) == Some(true);
    pg().done_popup_acks.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
    ok
}
pub fn send_done_popup_close() { try_write("DONEPOPUPCLOSE"); }
pub fn send_settings_dirty(dirty: bool) {
    try_write(if dirty { "SETTINGSDIRTY 1" } else { "SETTINGSDIRTY 0" });
}
pub fn send_settings_leave(view: &str) {
    if matches!(view, "home" | "clips" | "setup" | "projector") {
        try_write(&format!("SETTINGSLEAVE {view}"));
    }
}
pub fn send_shell_pong(n: i32) {
    if n > 0 { try_write(&format!("SHELLPONG {n}")); }
}
pub fn send_settings_applied() { try_write("SETTINGSAPPLIED"); }
pub fn send_poll_settings() { try_write("POLLSETTINGS"); }
pub fn send_notifications_changed() { try_write("NOTIFY"); }
pub fn send_ui_confirm(kind: &str) {
    if !kind.is_empty() { try_write(&format!("CONFIRM {kind}")); }
}
