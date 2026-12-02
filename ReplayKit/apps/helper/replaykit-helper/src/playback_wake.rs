// holds a Windows display request while a clip plays. the clips page reports playback in leases so a page that dies mid-play cannot pin the display on. the request is held by a child process run as OBSReplayKit.exe (--playback-wake), since this helper runs under the obs64.exe role host and Windows matches the sleep override set for obs64.exe by image name, which swallowed a request made here.
use crate::log;
use crate::process_host;
use crate::win32;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE, PowerClearRequest,
    PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired, PowerSetRequest,
    SetThreadExecutionState,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, POWER_REQUEST_CONTEXT_FLAGS, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::core::PWSTR;

pub const MODE: &str = "--playback-wake";
const LEASE_SECONDS: u64 = 45;
const MAX_SOURCES: usize = 16;
const RETRY_BACKOFF_SECS: u64 = 5;

#[derive(Default)]
struct WakeState {
    leases: HashMap<String, Instant>,
    holder: Option<Child>,
    failure_logged: bool,
    retry_after: Option<Instant>,
    sweep_running: bool,
}

fn wake() -> &'static Mutex<WakeState> {
    static W: OnceLock<Mutex<WakeState>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(WakeState::default()))
}

pub fn report(source: &str, playing: bool) -> bool {
    let mut g = wake().lock().unwrap_or_else(|e| e.into_inner());
    if playing {
        if !g.leases.contains_key(source) && g.leases.len() >= MAX_SOURCES {
            prune(&mut g);
        }
        if g.leases.contains_key(source) || g.leases.len() < MAX_SOURCES {
            g.leases
                .insert(source.to_string(), Instant::now() + Duration::from_secs(LEASE_SECONDS));
        }
    } else {
        g.leases.remove(source);
    }
    update(&mut g);
    if playing && let Some(child) = g.holder.as_mut() {
        // ping the holder so it refreshes SetThreadExecutionState and resets the Windows display idle timer
        if let Some(stdin) = child.stdin.as_mut()
            && stdin.write_all(b"k\n").and_then(|_| stdin.flush()).is_err()
        {
            update(&mut g);
        }
    }
    holder_alive(&mut g)
}

pub fn release_all() {
    let mut g = wake().lock().unwrap_or_else(|e| e.into_inner());
    g.leases.clear();
    release(&mut g);
    g.retry_after = None;
}

pub fn status() -> Value {
    let mut g = wake().lock().unwrap_or_else(|e| e.into_inner());
    prune(&mut g);
    let alive = holder_alive(&mut g);
    let pid = if alive { g.holder.as_ref().map(|c| c.id()) } else { None };
    json!({
        "ok": true,
        "holding": alive,
        "holderPid": pid,
        "leaseCount": g.leases.len(),
        "sources": g.leases.keys().cloned().collect::<Vec<_>>(),
    })
}

fn prune(g: &mut WakeState) {
    let now = Instant::now();
    g.leases.retain(|_, exp| *exp > now);
}

fn holder_alive(g: &mut WakeState) -> bool {
    let Some(child) = g.holder.as_mut() else {
        return false;
    };
    matches!(child.try_wait(), Ok(None))
}

fn update(g: &mut WakeState) {
    prune(g);
    if !g.leases.is_empty() {
        if g.holder.is_some() && !holder_alive(g) {
            let code = g
                .holder
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
                .and_then(|s| s.code())
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".into());
            log_failure_once(g, &format!("the holder ended with code {code}"));
            g.holder = None;
            g.retry_after = Some(Instant::now() + Duration::from_secs(RETRY_BACKOFF_SECS));
        }
        let can_try = g.retry_after.is_none_or(|t| Instant::now() >= t);
        if g.holder.is_none() && can_try {
            hold(g);
        }
        if !g.sweep_running {
            g.sweep_running = true;
            let _ = std::thread::Builder::new().spawn(|| {
                struct SweepGuard;
                impl Drop for SweepGuard {
                    fn drop(&mut self) {
                        let mut st = wake().lock().unwrap_or_else(|e| e.into_inner());
                        st.sweep_running = false;
                    }
                }
                let _guard = SweepGuard;
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
                    std::thread::sleep(Duration::from_secs(5));
                    let mut st = wake().lock().unwrap_or_else(|e| e.into_inner());
                    update(&mut st);
                    if st.leases.is_empty() {
                        st.sweep_running = false;
                        break;
                    }
                }));
            });
        }
        return;
    }
    release(g);
    g.retry_after = None;
}

fn hold(g: &mut WakeState) {
    match Command::new(process_host::helper_executable())
        .arg(MODE)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            g.holder = Some(child);
            g.retry_after = None;
            g.failure_logged = false;
        }
        Err(e) => {
            log_failure_once(g, &format!("the holder could not start: {e}"));
            g.holder = None;
            g.retry_after = Some(Instant::now() + Duration::from_secs(RETRY_BACKOFF_SECS));
        }
    }
}

fn release(g: &mut WakeState) {
    let Some(mut child) = g.holder.take() else {
        return;
    };
    drop(child.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn log_failure_once(g: &mut WakeState, what: &str) {
    if g.failure_logged {
        return;
    }
    g.failure_logged = true;
    log::write(&format!(
        "PlaybackWake: {what}; the display may sleep while a clip plays."
    ));
}

fn assert_display_awake() -> bool {
    let flags = ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED;
    unsafe { SetThreadExecutionState(flags) != EXECUTION_STATE(0) }
}

pub fn run_holder() -> i32 {
    let mut reason = win32::to_wide("ReplayKit clip playback");
    let ctx = REASON_CONTEXT {
        Version: 0,
        Flags: POWER_REQUEST_CONTEXT_FLAGS(1),
        Reason: REASON_CONTEXT_0 {
            SimpleReasonString: PWSTR(reason.as_mut_ptr()),
        },
    };
    let handle = unsafe { PowerCreateRequest(&ctx) }
        .ok()
        .filter(|h| !h.is_invalid() && *h != INVALID_HANDLE_VALUE);
    let mut req_display = false;
    let mut req_system = false;
    if let Some(h) = handle {
        req_display = unsafe { PowerSetRequest(h, PowerRequestDisplayRequired).is_ok() };
        req_system = unsafe { PowerSetRequest(h, PowerRequestSystemRequired).is_ok() };
    }
    let exec_ok = assert_display_awake();
    if !req_display && !req_system && !exec_ok {
        if let Some(h) = handle {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        return 3;
    }
    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 64];
    while let Ok(n) = stdin.read(&mut buf) {
        if n == 0 {
            break;
        }
        // refresh on each keepalive so Windows resets both the display idle timer and screensaver countdown
        let _ = assert_display_awake();
    }
    unsafe {
        let _ = SetThreadExecutionState(ES_CONTINUOUS);
        if let Some(h) = handle {
            if req_display {
                let _ = PowerClearRequest(h, PowerRequestDisplayRequired);
            }
            if req_system {
                let _ = PowerClearRequest(h, PowerRequestSystemRequired);
            }
            let _ = CloseHandle(h);
        }
    }
    0
}
