// holds a Windows display request while a clip plays. the clips page reports playback in leases so a page that dies mid-play cannot pin the display on. the request is held by a child process run as OBSReplayKit.exe (--playback-wake), since this helper runs under the obs64.exe role host and Windows matches the sleep override set for obs64.exe by image name, which swallowed a request made here.
use crate::log;
use crate::process_host;
use crate::win32;
use std::collections::HashMap;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired,
    PowerRequestSystemRequired, PowerSetRequest,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, POWER_REQUEST_CONTEXT_FLAGS, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::core::PWSTR;

pub const MODE: &str = "--playback-wake";
const LEASE_SECONDS: u64 = 45;
const MAX_SOURCES: usize = 16;

#[derive(Default)]
struct WakeState {
    leases: HashMap<String, Instant>,
    holder: Option<Child>,
    failure_logged: bool,
    gave_up: bool,
    sweep_running: bool,
}

fn wake() -> &'static Mutex<WakeState> {
    static W: OnceLock<Mutex<WakeState>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(WakeState::default()))
}

pub fn report(source: &str, playing: bool) -> bool {
    let mut g = wake().lock().unwrap();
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
    holder_alive(&mut g)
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
            g.gave_up = true;
        }
        if g.holder.is_none() && !g.gave_up {
            hold(g);
        }
        if !g.sweep_running {
            g.sweep_running = true;
            std::thread::spawn(|| {
                loop {
                    std::thread::sleep(Duration::from_secs(5));
                    let mut st = wake().lock().unwrap();
                    update(&mut st);
                    if st.leases.is_empty() {
                        st.sweep_running = false;
                        break;
                    }
                }
            });
        }
        return;
    }
    release(g);
    g.gave_up = false;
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
        Ok(child) => g.holder = Some(child),
        Err(e) => {
            log_failure_once(g, &format!("the holder could not start: {e}"));
            g.holder = None;
            g.gave_up = true;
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

pub fn run_holder() -> i32 {
    let mut reason = win32::to_wide("ReplayKit clip playback");
    let ctx = REASON_CONTEXT {
        Version: 0,
        Flags: POWER_REQUEST_CONTEXT_FLAGS(1),
        Reason: REASON_CONTEXT_0 {
            SimpleReasonString: PWSTR(reason.as_mut_ptr()),
        },
    };
    let handle = match unsafe { PowerCreateRequest(&ctx) } {
        Ok(h) if !h.is_invalid() && h != INVALID_HANDLE_VALUE => h,
        _ => return 2,
    };
    let display = unsafe { PowerSetRequest(handle, PowerRequestDisplayRequired).is_ok() };
    let system = unsafe { PowerSetRequest(handle, PowerRequestSystemRequired).is_ok() };
    if !display && !system {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return 3;
    }
    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 64];
    while let Ok(n) = stdin.read(&mut buf) {
        if n == 0 {
            break;
        }
    }
    unsafe {
        let _ = PowerClearRequest(handle, PowerRequestDisplayRequired);
        let _ = PowerClearRequest(handle, PowerRequestSystemRequired);
        let _ = CloseHandle(handle);
    }
    0
}
