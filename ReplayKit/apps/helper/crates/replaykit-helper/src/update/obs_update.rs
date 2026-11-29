// development switch that checks GitHub for a newer OBS Studio release
use crate::config;
use crate::locales;
use crate::log;
use crate::pipe_client;
use crate::state::{constants, state};
use crate::win32;
use crate::winhttp;
use regex::Regex;
use serde_json::{Value, json};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const LATEST_RELEASE: &str = "https://api.github.com/repos/obsproject/obs-studio/releases/latest";
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);

#[repr(C)]
struct VsFixedFileInfo {
    signature: u32,
    struc_version: u32,
    file_version_ms: u32,
    file_version_ls: u32,
    product_version_ms: u32,
    product_version_ls: u32,
    file_flags_mask: u32,
    file_flags: u32,
    file_os: u32,
    file_type: u32,
    file_subtype: u32,
    file_date_ms: u32,
    file_date_ls: u32,
}

#[link(name = "version")]
unsafe extern "system" {
    fn GetFileVersionInfoSizeW(lptstr_filename: *const u16, lpdw_handle: *mut u32) -> u32;
    fn GetFileVersionInfoW(
        lptstr_filename: *const u16,
        dw_handle: u32,
        dw_len: u32,
        lp_data: *mut c_void,
    ) -> i32;
    fn VerQueryValueW(
        p_block: *const c_void,
        lp_sub_block: *const u16,
        lplp_buffer: *mut *mut c_void,
        pu_len: *mut u32,
    ) -> i32;
}

struct ObsUpdateState {
    started: bool,
    enabled: bool,
    latest: String,
    checked_at: Option<Instant>,
    ready_version: String,
}

impl Default for ObsUpdateState {
    fn default() -> Self {
        Self {
            started: false,
            enabled: false,
            latest: String::new(),
            checked_at: None,
            ready_version: String::new(),
        }
    }
}

fn st() -> &'static Mutex<ObsUpdateState> {
    static S: OnceLock<Mutex<ObsUpdateState>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(ObsUpdateState::default()))
}

fn running() -> &'static AtomicBool {
    static R: AtomicBool = AtomicBool::new(false);
    &R
}

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{1,4}\.\d{1,4}\.\d{1,4}$").unwrap())
}

fn set_ready(version: &str) {
    let changed = {
        let mut g = st().lock().unwrap();
        if g.ready_version == version {
            false
        } else {
            g.ready_version = version.to_string();
            true
        }
    };
    if changed {
        pipe_client::send_poll_settings();
    }
}

pub fn ready_version() -> String {
    st().lock().unwrap().ready_version.clone()
}

pub fn start() {
    let raw = config::read_settings_raw();
    let on = raw.get("developmentMode").and_then(Value::as_bool) == Some(true)
        && raw.get("checkObsUpdates").and_then(Value::as_bool) == Some(true);
    set_enabled(on);
    let spawn = {
        let mut g = st().lock().unwrap();
        if g.started {
            false
        } else {
            g.started = true;
            true
        }
    };
    if spawn {
        let _ = std::thread::Builder::new()
            .name("obs-update-check".into())
            .spawn(|| {
                while !state().is_shutdown() {
                    for _ in 0..(30 * 60) {
                        if state().is_shutdown() {
                            return;
                        }
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    check();
                }
            });
    }
}

pub fn set_enabled(on: bool) {
    let changed = {
        let mut g = st().lock().unwrap();
        if g.enabled == on {
            false
        } else {
            g.enabled = on;
            if on {
                g.checked_at = None;
            }
            true
        }
    };
    if !changed {
        return;
    }
    if !on {
        set_ready("");
        return;
    }
    std::thread::spawn(check);
}

pub fn preview_badge(version: &str) -> Value {
    let v = version.trim();
    if !v.is_empty() && !version_re().is_match(v) {
        return json!({ "ok": false, "message": locales::message("update.badVersion", &[]) });
    }
    set_ready(v);
    json!({ "ok": true, "obsUpdateReady": v })
}

fn parse_triple(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split('.');
    let a = parts.next()?.parse().ok()?;
    let b = parts.next()?.parse().ok()?;
    let c = parts.next()?.parse().ok()?;
    Some((a, b, c))
}

pub fn installed_version() -> Option<(u32, u32, u32)> {
    let exe = constants::resolve_obs_exe()?;
    let wide = win32::to_wide(&exe.to_string_lossy());
    let mut handle = 0u32;
    let size = unsafe { GetFileVersionInfoSizeW(wide.as_ptr(), &mut handle) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe { GetFileVersionInfoW(wide.as_ptr(), handle, size, buf.as_mut_ptr() as *mut c_void) } == 0 {
        return None;
    }
    let sub = win32::to_wide("\\");
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len = 0u32;
    if unsafe { VerQueryValueW(buf.as_ptr() as *const c_void, sub.as_ptr(), &mut ptr, &mut len) } == 0
        || ptr.is_null()
        || (len as usize) < std::mem::size_of::<VsFixedFileInfo>()
    {
        return None;
    }
    let info = unsafe { &*(ptr as *const VsFixedFileInfo) };
    let major = (info.file_version_ms >> 16) & 0xFFFF;
    let minor = info.file_version_ms & 0xFFFF;
    let build = (info.file_version_ls >> 16) & 0xFFFF;
    if major == 0 && minor == 0 && build == 0 {
        return None;
    }
    Some((major, minor, build))
}

pub fn installed_version_string() -> String {
    match installed_version() {
        Some((a, b, c)) => format!("{a}.{b}.{c}"),
        None => String::new(),
    }
}

fn check() {
    let (is_enabled, needs_fetch) = {
        let g = st().lock().unwrap();
        let due = g.checked_at.is_none_or(|t| t.elapsed() >= CHECK_EVERY);
        (g.enabled, due)
    };
    if !is_enabled || running().swap(true, Ordering::SeqCst) {
        return;
    }
    let result = (|| -> Result<(), String> {
        if needs_fetch {
            let resp = winhttp::get(
                LATEST_RELEASE,
                &[
                    ("User-Agent", "OBSReplayKit-ObsCheck"),
                    ("Accept", "application/vnd.github+json"),
                ],
                30_000,
            )?;
            if resp.status < 200 || resp.status >= 300 {
                return Err(format!("HTTP {}", resp.status));
            }
            let parsed: Value = serde_json::from_str(&resp.text()).map_err(|e| e.to_string())?;
            let tag = parsed.get("tag_name").and_then(Value::as_str).unwrap_or("");
            if !version_re().is_match(tag) {
                return Err(format!("GitHub named the latest OBS release {tag}"));
            }
            let mut g = st().lock().unwrap();
            g.latest = tag.to_string();
            g.checked_at = Some(Instant::now());
        }
        let (enabled_now, latest_now, prev_ready) = {
            let g = st().lock().unwrap();
            (g.enabled, g.latest.clone(), g.ready_version.clone())
        };
        let installed = installed_version();
        let ready = if enabled_now
            && let (Some(lat), Some(inst)) = (parse_triple(&latest_now), installed)
            && lat > inst
        {
            latest_now
        } else {
            String::new()
        };
        if ready != prev_ready {
            if !ready.is_empty() {
                let inst_s = installed
                    .map(|(a, b, c)| format!("{a}.{b}.{c}"))
                    .unwrap_or_default();
                log::write(&format!("obs update check: OBS {ready} is out, installed {inst_s}"));
            } else {
                log::write("obs update check: OBS is up to date");
            }
        }
        set_ready(&ready);
        Ok(())
    })();
    if let Err(e) = result {
        log::write(&format!("obs update check failed: {e}"));
    }
    running().store(false, Ordering::SeqCst);
}
