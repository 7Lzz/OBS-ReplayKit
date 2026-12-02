// install and rename the virtual audio device used for obs stream audio; the audio endpoint com interop lives in audio_helper.rs
use crate::audio_helper;
use crate::config;
use crate::voicemeeter::{self, VoicemeeterSnapshot};
use crate::win32::{self, RegKeyGuard, wide};
use regex::Regex;
use replaykit_shared::values::{
    AUDIO_ENDPOINTS_CABLE_RENDER_NAME, AUDIO_ENDPOINTS_CAPTURE_KEY,
    AUDIO_ENDPOINTS_FRIENDLY_NAME_VALUE, AUDIO_ENDPOINTS_RENDER_KEY,
    AUDIO_ENDPOINTS_SHARE_CABLE_NAME,
};
use replaykit_shared::windows_env;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, RegCreateKeyExW,
    RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, ENUM_SERVICE_STATUSW, EnumDependentServicesW,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE, SC_MANAGER_CONNECT,
    SERVICE_ACTIVE, SERVICE_CONTROL_STOP, SERVICE_ENUMERATE_DEPENDENTS, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED, StartServiceW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows::core::PCWSTR;
use zip::ZipArchive;

// post-install rename table -- the render endpoint is what obs monitors to, the loopback endpoint is what discord captures when the user selects it.
const ENDPOINT_RENAMES: &[(&str, &str)] = &[
    (AUDIO_ENDPOINTS_CABLE_RENDER_NAME, AUDIO_ENDPOINTS_SHARE_CABLE_NAME),
    ("CABLE In 16ch", "OBS Stream Audio (Surround)"),
    ("CABLE Output", "OBS Stream Audio Loopback"),
    ("CABLE Out 16ch", "OBS Stream Audio Loopback (Surround)"),
];

const DISCORD_PROCESS_NAMES: &[&str] = &[
    "Discord.exe",
    "DiscordCanary.exe",
    "DiscordPTB.exe",
    "DiscordDevelopment.exe",
    "DiscordSystemHelper.exe",
];

const DISCORD_RESTART_PROCESS_NAMES: &[&str] = &[
    "Discord.exe",
    "DiscordCanary.exe",
    "DiscordPTB.exe",
    "DiscordDevelopment.exe",
];

const FRIENDLY_NAME_VALUE: &str = AUDIO_ENDPOINTS_FRIENDLY_NAME_VALUE;
const HIDDEN_STATE_FLAG: u32 = 0x10000000;

// a cable that was already on the machine belongs to the user (streamers and voicemeeter setups often have one): replaykit borrows it for share preview, gives its endpoints their vb-audio names back on removal and never runs the uninstaller on it, so only a cable replaykit installed carries this mark
const OWNER_KEY: &str = r"SOFTWARE\OBS ReplayKit";
const OWNER_VALUE: &str = "InstalledVbCable";

const CREATE_NO_WINDOW: u32 = 0x08000000;

// matches a leading index prefix some endpoint friendly names carry (e.g. "2 - Speakers" -> "Speakers") before matching against the rename table.
fn leading_index_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\d+\s*-\s*").unwrap())
}

// guid-form device id of the current defualt playback (render) endpoint, or None.
fn get_default_playback(log: &mut dyn FnMut(&str)) -> Option<String> {
    match audio_helper::get_default_render() {
        Ok(v) => v,
        Err(e) => {
            log(&format!("warn: could not query default playback: {e}"));
            None
        }
    }
}

// guid-form device id of the current defualt capture (mic) endpoint, or None.
fn get_default_capture(log: &mut dyn FnMut(&str)) -> Option<String> {
    match audio_helper::get_default_capture() {
        Ok(v) => v,
        Err(e) => {
            log(&format!("warn: could not query default recording: {e}"));
            None
        }
    }
}

fn set_default_playback(device_id: &str, log: &mut dyn FnMut(&str)) -> bool {
    match audio_helper::set_default_render(device_id) {
        Ok(rc) => rc == 0,
        Err(e) => {
            log(&format!("warn: could not set default playback: {e}"));
            false
        }
    }
}

fn set_default_capture(device_id: &str, log: &mut dyn FnMut(&str)) -> bool {
    match audio_helper::set_default_capture(device_id) {
        Ok(rc) => rc == 0,
        Err(e) => {
            log(&format!("warn: could not set default recording: {e}"));
            false
        }
    }
}

// rename the installed audio endpoints to obs stream audio names and hide the surround ones
fn rename_endpoints(log: &mut dyn FnMut(&str)) {
    let rename_lookup: HashMap<&str, &str> = ENDPOINT_RENAMES.iter().copied().collect();
    let mut successes = 0i32;
    let mut hidden = 0i32;

    for data_flow in [0, 1] {
        let root = if data_flow == 0 {
            AUDIO_ENDPOINTS_RENDER_KEY
        } else {
            AUDIO_ENDPOINTS_CAPTURE_KEY
        };
        let Some(root_h) = win32::reg_open_read(HKEY_LOCAL_MACHINE, root, 0) else {
            continue;
        };
        let _root_guard = RegKeyGuard(root_h);
        for guid in win32::reg_enum_subkeys(root_h) {
            let endpoint_h = win32::reg_open_read(root_h, &guid, 0);
            let _endpoint_guard = endpoint_h.map(RegKeyGuard);
            let props_path = format!(r"{guid}\Properties");
            let Some(props_h) = win32::reg_open_read(root_h, &props_path, 0) else {
                continue;
            };
            let _props_guard = RegKeyGuard(props_h);
            let Some(cur) = win32::reg_query_sz(props_h, FRIENDLY_NAME_VALUE) else {
                continue;
            };
            if cur.is_empty() {
                continue;
            }
            let state = endpoint_h
                .and_then(|h| win32::reg_query_dword(h, "DeviceState"))
                .unwrap_or(0);

            let canonical = leading_index_prefix().replace(&cur, "").trim().to_string();
            let lower = canonical.to_ascii_lowercase();
            let hide_endpoint = lower.starts_with("cable in 16ch")
                || lower.starts_with("cable out 16ch")
                || lower == "obs stream audio (surround)"
                || lower == "obs stream audio loopback (surround)";

            let new_name: Option<&str> = if let Some(&mapped) = rename_lookup.get(canonical.as_str()) {
                Some(mapped)
            } else if lower.starts_with("cable input") {
                Some("OBS Stream Audio")
            } else if lower.starts_with("cable in 16ch") {
                Some("OBS Stream Audio (Surround)")
            } else if lower.starts_with("cable output") {
                Some("OBS Stream Audio Loopback")
            } else if lower.starts_with("cable out 16ch") {
                Some("OBS Stream Audio Loopback (Surround)")
            } else {
                None
            };

            if new_name.is_none() && !hide_endpoint {
                continue;
            }

            let device_id = format!("{{0.0.{data_flow}.00000000}}.{guid}");
            if let Some(target_name) = new_name {
                let rc = match audio_helper::rename_endpoint(&device_id, target_name) {
                    Ok(v) => v,
                    Err(e) => {
                        log(&format!("warn: rename {cur} failed: {e}"));
                        -1
                    }
                };
                if rc == 0 {
                    successes += 1;
                    log(&format!("renamed: {cur} -> {target_name}"));
                } else {
                    log(&format!("rename FAILED for {cur}: rc=0x{:x}", rc as u32));
                }
            }
            if hide_endpoint && (state & HIDDEN_STATE_FLAG) == 0 {
                let label = new_name.unwrap_or(&cur);
                let vrc = match audio_helper::set_endpoint_visible(&device_id, false) {
                    Ok(v) => v,
                    Err(e) => {
                        log(&format!("warn: hide {label} failed: {e}"));
                        -1
                    }
                };
                if vrc == 0 {
                    hidden += 1;
                    log(&format!("hidden: {label}"));
                } else {
                    log(&format!("hide FAILED for {label}: rc=0x{:x}", vrc as u32));
                }
            }
        }
    }

    if successes + hidden > 0 {
        bounce_audio_services(log);
        log(&format!("renames={successes} hidden={hidden}"));
    } else {
        log("renames=0 hidden=0 audio-stack=unchanged");
    }
}

fn installed_by_replaykit() -> bool {
    let Some(h) = win32::reg_open_read(HKEY_LOCAL_MACHINE, OWNER_KEY, 0) else {
        return false;
    };
    let _g = RegKeyGuard(h);
    win32::reg_query_dword(h, OWNER_VALUE) == Some(1)
}

fn mark_installed_by_replaykit(installed: bool, log: &mut dyn FnMut(&str)) {
    let wkey = wide(OWNER_KEY);
    let wval = wide(OWNER_VALUE);
    if installed {
        let mut h = HKEY::default();
        let res = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(wkey.as_ptr()),
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut h,
                None,
            )
        };
        if res.is_err() {
            log(&format!(
                "warn: could not record who installed OBS Stream Audio: {:?}",
                res
            ));
            return;
        }
        let _g = RegKeyGuard(h);
        let one: u32 = 1;
        let bytes = one.to_le_bytes();
        let sres = unsafe { RegSetValueExW(h, PCWSTR(wval.as_ptr()), Some(0), REG_DWORD, Some(&bytes)) };
        if sres.is_err() {
            log(&format!(
                "warn: could not record who installed OBS Stream Audio: {:?}",
                sres
            ));
        }
    } else {
        let mut h = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(wkey.as_ptr()),
                Some(0),
                KEY_SET_VALUE,
                &mut h,
            )
        }
        .is_ok()
        {
            let _g = RegKeyGuard(h);
            let _ = unsafe { RegDeleteValueW(h, PCWSTR(wval.as_ptr())) };
        }
    }
}

// undoes RenameEndpoints on a cable of the user: the vb-audio names come back and the surround endpoints show again
fn restore_endpoint_names(log: &mut dyn FnMut(&str)) {
    let restore_lookup: HashMap<String, &str> = ENDPOINT_RENAMES
        .iter()
        .map(|&(orig, new_name)| (new_name.to_ascii_lowercase(), orig))
        .collect();
    let mut changes = 0i32;

    for data_flow in [0, 1] {
        let root = if data_flow == 0 {
            AUDIO_ENDPOINTS_RENDER_KEY
        } else {
            AUDIO_ENDPOINTS_CAPTURE_KEY
        };
        let Some(root_h) = win32::reg_open_read(HKEY_LOCAL_MACHINE, root, 0) else {
            continue;
        };
        let _root_guard = RegKeyGuard(root_h);
        for guid in win32::reg_enum_subkeys(root_h) {
            let endpoint_h = win32::reg_open_read(root_h, &guid, 0);
            let _endpoint_guard = endpoint_h.map(RegKeyGuard);
            let props_path = format!(r"{guid}\Properties");
            let Some(props_h) = win32::reg_open_read(root_h, &props_path, 0) else {
                continue;
            };
            let _props_guard = RegKeyGuard(props_h);
            let Some(cur) = win32::reg_query_sz(props_h, FRIENDLY_NAME_VALUE) else {
                continue;
            };
            if cur.is_empty() {
                continue;
            }
            let canonical = leading_index_prefix().replace(&cur, "").trim().to_string();
            let Some(&original) = restore_lookup.get(&canonical.to_ascii_lowercase()) else {
                continue;
            };
            let device_id = format!("{{0.0.{data_flow}.00000000}}.{guid}");
            let rc = match audio_helper::rename_endpoint(&device_id, original) {
                Ok(v) => v,
                Err(e) => {
                    log(&format!("warn: rename {cur} failed: {e}"));
                    -1
                }
            };
            if rc == 0 {
                changes += 1;
                log(&format!("renamed back: {cur} -> {original}"));
            } else {
                log(&format!("rename back FAILED for {cur}: rc=0x{:x}", rc as u32));
            }
            let state = endpoint_h
                .and_then(|h| win32::reg_query_dword(h, "DeviceState"))
                .unwrap_or(0);
            if (state & HIDDEN_STATE_FLAG) != 0 {
                let vrc = match audio_helper::set_endpoint_visible(&device_id, true) {
                    Ok(v) => v,
                    Err(e) => {
                        log(&format!("warn: show {original} failed: {e}"));
                        -1
                    }
                };
                if vrc == 0 {
                    changes += 1;
                    log(&format!("shown again: {original}"));
                }
            }
        }
    }
    if changes > 0 {
        bounce_audio_services(log);
    }
}

struct ScHandleGuard(SC_HANDLE);
impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

fn query_service_state(svc: SC_HANDLE) -> Option<u32> {
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(svc, &mut status) }.ok()?;
    Some(status.dwCurrentState.0)
}

fn wait_service_state(svc: SC_HANDLE, desired: u32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if query_service_state(svc) == Some(desired) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn stop_service(scm: SC_HANDLE, name: &str) {
    let wname = wide(name);
    let Ok(svc) = (unsafe {
        OpenServiceW(scm, PCWSTR(wname.as_ptr()), SERVICE_QUERY_STATUS | SERVICE_STOP)
    }) else {
        return;
    };
    let _g = ScHandleGuard(svc);
    if query_service_state(svc) == Some(SERVICE_STOPPED.0) {
        return;
    }
    let mut status = SERVICE_STATUS::default();
    if unsafe { ControlService(svc, SERVICE_CONTROL_STOP, &mut status) }.is_ok() {
        wait_service_state(svc, SERVICE_STOPPED.0, Duration::from_secs(5));
    }
}

fn start_service(scm: SC_HANDLE, name: &str) {
    let wname = wide(name);
    let Ok(svc) = (unsafe {
        OpenServiceW(scm, PCWSTR(wname.as_ptr()), SERVICE_QUERY_STATUS | SERVICE_START)
    }) else {
        return;
    };
    let _g = ScHandleGuard(svc);
    if query_service_state(svc) == Some(SERVICE_RUNNING.0) {
        return;
    }
    if unsafe { StartServiceW(svc, None) }.is_ok() {
        wait_service_state(svc, SERVICE_RUNNING.0, Duration::from_secs(5));
    }
}

fn service_status_label(scm: SC_HANDLE, name: &str) -> &'static str {
    let wname = wide(name);
    let Ok(svc) = (unsafe { OpenServiceW(scm, PCWSTR(wname.as_ptr()), SERVICE_QUERY_STATUS) }) else {
        return "unknown";
    };
    let _g = ScHandleGuard(svc);
    match query_service_state(svc) {
        Some(1) => "Stopped",
        Some(2) => "StartPending",
        Some(3) => "StopPending",
        Some(4) => "Running",
        Some(5) => "ContinuePending",
        Some(6) => "PausePending",
        Some(7) => "Paused",
        _ => "unknown",
    }
}

// restarts AudioEndpointBuilder with the services that depend on it, so windows reads the new endpoint names; the scm does not stop dependents itself, so dependent services are walked by hand.
fn bounce_audio_services(log: &mut dyn FnMut(&str)) {
    let Ok(scm) = (unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }) else {
        log(&format!(
            "warn: could not bounce audio services: {}",
            io::Error::last_os_error()
        ));
        return;
    };
    let _scm_guard = ScHandleGuard(scm);

    let waeb = wide("AudioEndpointBuilder");
    if let Ok(aeb) = unsafe {
        OpenServiceW(
            scm,
            PCWSTR(waeb.as_ptr()),
            SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS | SERVICE_STOP | SERVICE_START,
        )
    } {
        let _aeb_guard = ScHandleGuard(aeb);
        // enumerate running dependent services
        let mut needed = 0u32;
        let mut count = 0u32;
        let _ = unsafe { EnumDependentServicesW(aeb, SERVICE_ACTIVE, None, 0, &mut needed, &mut count) };
        if needed > 0 && (unsafe { windows::Win32::Foundation::GetLastError() } == ERROR_MORE_DATA) {
            let mut buf = vec![0u8; needed as usize];
            if unsafe {
                EnumDependentServicesW(
                    aeb,
                    SERVICE_ACTIVE,
                    Some(buf.as_mut_ptr() as *mut ENUM_SERVICE_STATUSW),
                    needed,
                    &mut needed,
                    &mut count,
                )
            }
            .is_ok()
            {
                let entries = unsafe {
                    std::slice::from_raw_parts(
                        buf.as_ptr() as *const ENUM_SERVICE_STATUSW,
                        count as usize,
                    )
                };
                for entry in entries {
                    if entry.ServiceStatus.dwCurrentState == SERVICE_RUNNING
                        && let Ok(dep_name) = unsafe { entry.lpServiceName.to_string() }
                    {
                        stop_service(scm, &dep_name);
                    }
                }
            }
        }
        if query_service_state(aeb) != Some(SERVICE_STOPPED.0) {
            let mut status = SERVICE_STATUS::default();
            if unsafe { ControlService(aeb, SERVICE_CONTROL_STOP, &mut status) }.is_ok() {
                wait_service_state(aeb, SERVICE_STOPPED.0, Duration::from_secs(5));
            }
        }
        if query_service_state(aeb) != Some(SERVICE_RUNNING.0)
            && unsafe { StartServiceW(aeb, None) }.is_ok()
        {
            wait_service_state(aeb, SERVICE_RUNNING.0, Duration::from_secs(5));
        }
    }

    start_service(scm, "Audiosrv");
    thread::sleep(Duration::from_millis(500));
    let aeb_status = service_status_label(scm, "AudioEndpointBuilder");
    let asr_status = service_status_label(scm, "Audiosrv");
    log(&format!("audio-stack=AEB:{aeb_status} Audiosrv:{asr_status}"));
}

pub fn is_vbcable_installed() -> bool {
    windows_env::vb_cable_installed()
}

// true when the cable is installed AND its render endpoint already carries the "OBS Stream Audio" name -- i.e. EnsureVbcable has nothing to do, so the setup step can skip it (no installer, no audiosrv bounce).
pub fn is_share_audio_ready() -> bool {
    if !is_vbcable_installed() {
        return false;
    }
    let Some(root_h) = win32::reg_open_read(HKEY_LOCAL_MACHINE, AUDIO_ENDPOINTS_RENDER_KEY, 0) else {
        return false;
    };
    let _g = RegKeyGuard(root_h);
    for guid in win32::reg_enum_subkeys(root_h) {
        let props_path = format!(r"{guid}\Properties");
        let Some(props_h) = win32::reg_open_read(root_h, &props_path, 0) else {
            continue;
        };
        let _pg = RegKeyGuard(props_h);
        if let Some(name) = win32::reg_query_sz(props_h, FRIENDLY_NAME_VALUE)
            && name.to_ascii_lowercase().contains("obs stream audio")
        {
            return true;
        }
    }
    false
}

// running discord processes as (pid, "Name.exe", exe path); Name keeps the .exe so DiscordRestartProcessNames matches.
fn query_discord_processes() -> Vec<(u32, String, String)> {
    let procs = win32::list_processes_by_names(DISCORD_PROCESS_NAMES);
    let mut results = Vec::new();
    for p in procs {
        let canonical = DISCORD_PROCESS_NAMES
            .iter()
            .find(|&&name| name.eq_ignore_ascii_case(&p.exe_name))
            .copied()
            .unwrap_or(&p.exe_name)
            .to_string();
        let path = p
            .image_path
            .map(|pb| pb.to_string_lossy().into_owned())
            .unwrap_or_default();
        results.push((p.pid, canonical, path));
    }
    results
}

// unpack the bundled audio-driver installer into a temp directory.
fn extract_driver_pack(log: &mut dyn FnMut(&str)) -> Option<PathBuf> {
    let Ok(installers_zip) = config::installers_zip() else {
        return None;
    };
    if !installers_zip.is_file() {
        log(&format!(
            "(no {} bundled)",
            installers_zip.file_name().and_then(|s| s.to_str()).unwrap_or("")
        ));
        return None;
    }
    let tmpdir = std::env::temp_dir().join(format!(
        "obsreplaykit_vbcable_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let extract_res = (|| -> Result<(), String> {
        let outer_file = File::open(&installers_zip).map_err(|e| e.to_string())?;
        let mut outer = ZipArchive::new(outer_file).map_err(|e| e.to_string())?;
        let mut pack_entry = match outer.by_name(config::VBCABLE_DRIVER_PACK_NAME) {
            Ok(e) => e,
            Err(_) => {
                log(&format!(
                    "(OBS Stream Audio installer not in {} - skipping)",
                    installers_zip.file_name().and_then(|s| s.to_str()).unwrap_or("")
                ));
                return Err(String::new());
            }
        };
        fs::create_dir_all(&tmpdir).map_err(|e| e.to_string())?;
        let inner_zip_path = std::env::temp_dir().join(format!(
            "obsreplaykit_vbcable_inner_{}.zip",
            uuid::Uuid::new_v4().simple()
        ));
        let inner_res = (|| -> Result<(), String> {
            let mut inner_out = File::create(&inner_zip_path).map_err(|e| e.to_string())?;
            io::copy(&mut pack_entry, &mut inner_out).map_err(|e| e.to_string())?;
            drop(inner_out);

            let inner_file = File::open(&inner_zip_path).map_err(|e| e.to_string())?;
            let mut inner = ZipArchive::new(inner_file).map_err(|e| e.to_string())?;
            for i in 0..inner.len() {
                let mut entry = inner.by_index(i).map_err(|e| e.to_string())?;
                let Some(enclosed) = entry.enclosed_name() else {
                    continue;
                };
                let dest = tmpdir.join(enclosed);
                if entry.is_dir() {
                    fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
                } else {
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    let mut out = File::create(&dest).map_err(|e| e.to_string())?;
                    io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
                }
            }
            Ok(())
        })();
        let _ = fs::remove_file(&inner_zip_path);
        inner_res
    })();

    if let Err(e) = extract_res {
        if !e.is_empty() {
            log(&format!("failed to extract OBS Stream Audio installer: {e}"));
        }
        return None;
    }

    let setup = tmpdir.join(config::VBCABLE_SETUP_EXE_NAME);
    if !setup.is_file() {
        log(&format!(
            "warn: {} not found after extraction",
            config::VBCABLE_SETUP_EXE_NAME
        ));
        let _ = fs::remove_dir_all(&tmpdir);
        return None;
    }
    Some(tmpdir)
}

fn run_vbcable_exe(setup: &Path, args: &[&str], timeout_secs: u64) -> Result<(i32, String), String> {
    let mut child = Command::new(setup)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let _out_handle = thread::spawn(move || {
        if let Some(mut s) = stdout_pipe {
            let mut sink = Vec::new();
            let _ = io::Read::read_to_end(&mut s, &mut sink);
        }
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let _ = io::Read::read_to_end(&mut s, &mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("TIMEOUT".into());
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let stderr = err_handle.join().unwrap_or_default();
    Ok((status.code().unwrap_or(-1), stderr))
}

// install the obs stream audio device and restore the users audio defaults.
pub fn install_vbcable(log: &mut dyn FnMut(&str)) -> bool {
    if is_vbcable_installed() {
        log("OBS Stream Audio device already installed");
        return true;
    }

    // a mark left from a cable that has since been removed by hand must not make a later cable of the user look like ours
    mark_installed_by_replaykit(false, log);
    let Some(pack_dir) = extract_driver_pack(log) else {
        return false;
    };

    let saved_render = get_default_playback(log);
    let saved_capture = get_default_capture(log);
    let voicemeeter_snapshot = voicemeeter::snapshot_voicemeeter_inputs(log);
    if let Some(ref r) = saved_render {
        log(&format!("saved current default playback:  {r}"));
    } else {
        log("warn: couldn't query current default playback - cannot restore after install");
    }
    if let Some(ref c) = saved_capture {
        log(&format!("saved current default recording: {c}"));
    } else {
        log("warn: couldn't query current default recording - cannot restore after install");
    }

    log("running OBS Stream Audio installer...");
    log("    Windows Security may prompt for an audio driver - click Install");

    let setup = pack_dir.join(config::VBCABLE_SETUP_EXE_NAME);
    let run_res = run_vbcable_exe(&setup, &["-i", "-h"], 300);
    let _ = fs::remove_dir_all(&pack_dir);

    let (exit_code, stderr) = match run_res {
        Ok(v) => v,
        Err(e) if e == "TIMEOUT" => {
            log("OBS Stream Audio installer timed out after 300s");
            return false;
        }
        Err(e) => {
            log(&format!("OBS Stream Audio installer launch failed: {e}"));
            return false;
        }
    };

    if exit_code != 0 {
        log(&format!("OBS Stream Audio installer exited with code {exit_code}"));
        if !stderr.trim().is_empty()
            && let Some(first) = stderr.trim().lines().next()
        {
            log(&format!("stderr: {first}"));
        }
        return false;
    }

    if !is_vbcable_installed() {
        log("OBS Stream Audio installer ran but the driver was not detected");
        return false;
    }
    mark_installed_by_replaykit(true, log);

    // rename before restoring defaults: both bounce audiosrv, so pay the audio-interrupt cost once.
    rename_endpoints(log);

    restore_audio_defaults(
        saved_render.as_deref(),
        saved_capture.as_deref(),
        voicemeeter_snapshot.as_ref(),
        log,
    );

    log("OBS Stream Audio device installed");
    true
}

// the rename and the driver install both bounce the audio stack, which can move the windows defaults and the voicemeeter inputs, so what was saved before is put back
fn restore_audio_defaults(
    saved_render: Option<&str>,
    saved_capture: Option<&str>,
    voicemeeter_snapshot: Option<&VoicemeeterSnapshot>,
    log: &mut dyn FnMut(&str),
) {
    if let Some(r) = saved_render {
        if set_default_playback(r, log) {
            log(&format!("restored default playback  -> {r}"));
        } else {
            log("warn: failed to restore default playback - fix manually in Sound settings");
        }
    }
    if let Some(c) = saved_capture {
        if set_default_capture(c, log) {
            log(&format!("restored default recording -> {c}"));
        } else {
            log("warn: failed to restore default recording - fix manually in Sound settings");
        }
    }
    voicemeeter::restore_voicemeeter_inputs(voicemeeter_snapshot, log);
}

// install obs stream audio if it is missing.
pub fn ensure_vbcable(log: &mut dyn FnMut(&str)) -> bool {
    if is_vbcable_installed() {
        log("OBS Stream Audio device already installed");
        let saved_render = get_default_playback(log);
        let saved_capture = get_default_capture(log);
        let voicemeeter_snapshot = voicemeeter::snapshot_voicemeeter_inputs(log);
        rename_endpoints(log);
        restore_audio_defaults(
            saved_render.as_deref(),
            saved_capture.as_deref(),
            voicemeeter_snapshot.as_ref(),
            log,
        );
        return true;
    }
    install_vbcable(log)
}

// stop discord variants that commonly hold the replaykit cable open.
fn stop_discord_for_driver_uninstall(log: &mut dyn FnMut(&str)) -> (bool, Vec<String>) {
    let procs = query_discord_processes();
    let mut seen_paths = HashSet::new();
    let mut restart_paths = Vec::new();
    for (_, name, path) in &procs {
        if DISCORD_RESTART_PROCESS_NAMES.iter().any(|&n| n == name)
            && !path.trim().is_empty()
            && seen_paths.insert(path.clone())
        {
            restart_paths.push(path.clone());
        }
    }

    let mut stopped = 0i32;
    for (pid, _, _) in &procs {
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, *pid) {
                if TerminateProcess(h, 1).is_ok() {
                    let _ = WaitForSingleObject(h, 2000);
                    stopped += 1;
                }
                let _ = CloseHandle(h);
            }
        }
        // already exited, or couldnt be killed -- the remaining-count check below is what actually gates success.
    }
    if stopped > 0 {
        thread::sleep(Duration::from_millis(1200));
    }

    let remaining = query_discord_processes();
    if stopped > 0 {
        log(&format!(
            "stopped Discord audio client(s) before driver removal ({stopped})"
        ));
    }
    if !remaining.is_empty() {
        log(&format!(
            "OBS Stream Audio cleanup blocked by Discord: {} Discord process(es) still running",
            remaining.len()
        ));
        return (false, restart_paths);
    }
    (true, restart_paths)
}

// explorer starts each one from a shortcut at the level of the signed in user, so discord does not come back with the administrator token of this setup; one shortcut per app, since explorer reads it after this returns
fn restart_discord_apps(paths: &[String], log: &mut dyn FnMut(&str)) {
    let mut seen = HashSet::new();
    let mut index = 0i32;
    for exe in paths {
        if !seen.insert(exe.clone()) {
            continue;
        }
        let exe_path = Path::new(exe);
        if !exe_path.is_file() {
            continue;
        }
        let link = windows_env::temp_scratch().join(format!("discord-restart-{index}.lnk"));
        index += 1;
        if windows_env::shell_launch_start(exe_path, "", &link, |m| log(m)) {
            log(&format!("restarted Discord -> {exe}"));
        } else {
            log(&format!("warn: could not restart Discord at {exe}"));
        }
    }
}

// uninstall the obs stream audio virtual audio driver.
pub fn uninstall_vbcable(log: &mut dyn FnMut(&str)) -> bool {
    if !is_vbcable_installed() {
        mark_installed_by_replaykit(false, log);
        return true;
    }
    if !installed_by_replaykit() {
        log("VB-Audio Virtual Cable was not installed by ReplayKit -- leaving the driver in place and giving its endpoints their names back");
        restore_endpoint_names(log);
        return true;
    }

    let (ok_to_uninstall, restart_apps) = stop_discord_for_driver_uninstall(log);
    if !ok_to_uninstall {
        restart_discord_apps(&restart_apps, log);
        return false;
    }

    let Some(pack_dir) = extract_driver_pack(log) else {
        restart_discord_apps(&restart_apps, log);
        return false;
    };

    let setup = pack_dir.join(config::VBCABLE_SETUP_EXE_NAME);
    let run_res = run_vbcable_exe(&setup, &["-u", "-h"], 300);
    // the one place the pack goes and discord comes back, however the uninstaller ended
    let _ = fs::remove_dir_all(&pack_dir);
    restart_discord_apps(&restart_apps, log);

    let exit_code = match run_res {
        Ok((code, _)) => code,
        Err(e) if e == "TIMEOUT" => {
            log("OBS Stream Audio uninstaller timed out after 300s");
            return false;
        }
        Err(e) => {
            log(&format!("OBS Stream Audio uninstaller launch failed: {e}"));
            return false;
        }
    };

    if exit_code != 0 {
        log(&format!(
            "OBS Stream Audio uninstaller exited with code {exit_code}"
        ));
        return false;
    }

    if is_vbcable_installed() {
        return false;
    }
    mark_installed_by_replaykit(false, log);
    true
}
