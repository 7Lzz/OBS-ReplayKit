// windows facts both apps share: monitors, the clip folder, capture method, shell launch, the vb-cable driver, audio endpoints, video tools, obs exit and the temp layout
use crate::shared_values::{
    AUDIO_ENDPOINTS_CABLE_RENDER_NAME, AUDIO_ENDPOINTS_FRIENDLY_NAME_VALUE,
    AUDIO_ENDPOINTS_RENDER_KEY, AUDIO_ENDPOINTS_SHARE_CABLE_NAME, TEMP_LAYOUT_FOLDER,
    TEMP_LAYOUT_LOGS_FOLDER, TEMP_LAYOUT_SCRATCH_FOLDER, TEMP_LAYOUT_UPDATE_FOLDER_PREFIX,
};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW,
    MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
    RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Videos, IShellLinkW, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath, ShellLink,
};
use windows::core::{BOOL, Interface, PCWSTR};

pub const VIDEO_TOOLS_ARCHIVE_URL: &str = "https://raw.githubusercontent.com/7Lzz/OBS-ReplayKit/cba0a30cb3112f649dbb51dcef987ca3189654f5/ReplayKit/downloads/ffmpeg-tools.zip";
pub const VIDEO_TOOLS_FFMPEG_SHA256: &str = "ed8f66cb877087a96f5bbb40a2944f0e764f2ad8870d5cb647360d912e62bc07";
pub const VIDEO_TOOLS_FFPROBE_SHA256: &str = "df0199f606faa88e9ad192732a7c3987acfb647663534c297772e17730611a08";
pub const VIDEO_TOOLS_ENCODER_ALIAS: &str = "OBSReplayKit-Encoder.exe";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_os(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn from_ltrb(l: i32, t: i32, r: i32, b: i32) -> Self {
        Self { x: l, y: t, width: r - l, height: b - t }
    }
    pub fn left(&self) -> i32 { self.x }
    pub fn top(&self) -> i32 { self.y }
    pub fn right(&self) -> i32 { self.x + self.width }
    pub fn bottom(&self) -> i32 { self.y + self.height }
}

#[derive(Clone, Debug)]
pub struct DisplayMonitor {
    pub device: String,
    pub primary: bool,
    pub bounds: Rect,
    pub work_area: Rect,
}

fn describe_monitor(monitor: HMONITOR) -> Option<DisplayMonitor> {
    if monitor.is_invalid() {
        return None;
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo as *mut _ as *mut _) };
    if !ok.as_bool() {
        return None;
    }
    let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
    let device = String::from_utf16_lossy(&info.szDevice[..len]);
    let m = info.monitorInfo.rcMonitor;
    let w = info.monitorInfo.rcWork;
    Some(DisplayMonitor {
        device,
        primary: (info.monitorInfo.dwFlags & 1) != 0,
        bounds: Rect::from_ltrb(m.left, m.top, m.right, m.bottom),
        work_area: Rect::from_ltrb(w.left, w.top, w.right, w.bottom),
    })
}

unsafe extern "system" fn enum_monitor_cb(monitor: HMONITOR, _hdc: HDC, _rect: *mut RECT, data: LPARAM) -> BOOL {
    let list = unsafe { &mut *(data.0 as *mut Vec<DisplayMonitor>) };
    if let Some(m) = describe_monitor(monitor) {
        list.push(m);
    }
    BOOL(1)
}

pub fn list_monitors() -> Result<Vec<DisplayMonitor>, String> {
    let mut list: Vec<DisplayMonitor> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_cb),
            LPARAM(&mut list as *mut Vec<DisplayMonitor> as isize),
        )
    };
    if ok.as_bool() {
        Ok(list)
    } else {
        Err("EnumDisplayMonitors failed".into())
    }
}

pub fn primary_monitor() -> Option<DisplayMonitor> {
    list_monitors().ok()?.into_iter().find(|m| m.primary)
}

pub fn nearest_monitor_for_hwnd(hwnd: HWND) -> Option<DisplayMonitor> {
    describe_monitor(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
}

pub fn nearest_monitor_for_point(x: i32, y: i32) -> Option<DisplayMonitor> {
    describe_monitor(unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) })
}

pub fn default_clip_dir() -> PathBuf {
    if let Ok(pw) = unsafe { SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DONT_VERIFY, None) } {
        let s = unsafe { pw.to_string().unwrap_or_default() };
        unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(pw.0 as _)) };
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    legacy_clip_dir()
}

pub fn legacy_clip_dir() -> PathBuf {
    let profile = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\Default".into());
    PathBuf::from(profile).join("Videos")
}

pub fn legacy_clip_dir_with_clips() -> Option<PathBuf> {
    let legacy = legacy_clip_dir();
    let def = default_clip_dir();
    if legacy.to_string_lossy().trim_end_matches('\\').eq_ignore_ascii_case(def.to_string_lossy().trim_end_matches('\\'))
        || !legacy.is_dir()
    {
        return None;
    }
    fn has_clip(dir: &Path) -> bool {
        let Ok(entries) = fs::read_dir(dir) else { return false };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if has_clip(&p) {
                    return true;
                }
            } else if let Some(ext) = p.extension().and_then(|s| s.to_str())
                && matches!(ext.to_ascii_lowercase().as_str(), "mp4" | "mkv" | "mov")
            {
                return true;
            }
        }
        false
    }
    if has_clip(&legacy) { Some(legacy) } else { None }
}

pub const CAPTURE_AUTO: i32 = 0;
pub const CAPTURE_DXGI: i32 = 1;
pub const CAPTURE_WGC: i32 = 2;
pub const CAPTURE_METHOD_KEY: &str = "method";

pub fn windows_build() -> i32 {
    static BUILD: OnceLock<i32> = OnceLock::new();
    *BUILD.get_or_init(|| {
        let key_path = wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
        let mut hkey = HKEY::default();
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(key_path.as_ptr()), Some(0), KEY_READ, &mut hkey) }.is_err() {
            return 0;
        }
        let val = reg_read_sz(hkey, "CurrentBuildNumber").and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
        let _ = unsafe { RegCloseKey(hkey) };
        val
    })
}

pub fn prefer_wgc() -> bool {
    windows_build() >= 22000
}

pub fn display_capture_default(settings: Option<&serde_json::Map<String, serde_json::Value>>) -> Option<i32> {
    if !prefer_wgc() {
        return None;
    }
    if let Some(map) = settings
        && let Some(v) = map.get(CAPTURE_METHOD_KEY)
        && !v.is_null()
    {
        return None;
    }
    Some(CAPTURE_WGC)
}

fn reg_read_sz(hkey: HKEY, name: &str) -> Option<String> {
    let wname = wide(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut size = 0u32;
    if unsafe { RegQueryValueExW(hkey, PCWSTR(wname.as_ptr()), None, Some(&mut ty), None, Some(&mut size)) }.is_err()
        || ty != REG_SZ
        || size < 2
    {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    if unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut size),
        )
    }
    .is_err()
    {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn reg_read_dword(hkey: HKEY, name: &str) -> Option<u32> {
    let wname = wide(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut val = 0u32;
    let mut size = 4u32;
    if unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
    }
    .is_err()
        || ty != REG_DWORD
    {
        return None;
    }
    Some(val)
}

pub fn vb_cable_installed() -> bool {
    let key_path = wide(r"SYSTEM\CurrentControlSet\Control\Class\{4d36e96c-e325-11ce-bfc1-08002be10318}");
    let mut root = HKEY::default();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(key_path.as_ptr()), Some(0), KEY_READ, &mut root) }.is_err() {
        return false;
    }
    let mut index = 0u32;
    let mut found = false;
    loop {
        let mut name_buf = [0u16; 64];
        let mut name_len = name_buf.len() as u32;
        if unsafe {
            RegEnumKeyExW(
                root,
                index,
                Some(windows::core::PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        }
        .is_err()
        {
            break;
        }
        index += 1;
        let sub = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        if sub.len() != 4 || !sub.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let wsub = wide(&sub);
        let mut dev = HKEY::default();
        if unsafe { RegOpenKeyExW(root, PCWSTR(wsub.as_ptr()), Some(0), KEY_READ, &mut dev) }.is_ok() {
            if let Some(desc) = reg_read_sz(dev, "DriverDesc")
                && desc.to_ascii_lowercase().contains("vb-audio virtual cable")
            {
                found = true;
            }
            let _ = unsafe { RegCloseKey(dev) };
            if found {
                break;
            }
        }
    }
    let _ = unsafe { RegCloseKey(root) };
    found
}

pub fn find_share_cable() -> Option<(String, String)> {
    let key_path = wide(AUDIO_ENDPOINTS_RENDER_KEY);
    let mut root = HKEY::default();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(key_path.as_ptr()), Some(0), KEY_READ, &mut root) }.is_err() {
        return None;
    }
    let lead_re = Regex::new(r"^\s*\d+\s*-\s*").unwrap();
    let skip_re = Regex::new(r"(?i)surround|16ch|loopback|do not select").unwrap();
    let mut candidates: Vec<(i32, String, String)> = Vec::new();
    let mut index = 0u32;
    loop {
        let mut name_buf = [0u16; 128];
        let mut name_len = name_buf.len() as u32;
        if unsafe {
            RegEnumKeyExW(
                root,
                index,
                Some(windows::core::PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        }
        .is_err()
        {
            break;
        }
        index += 1;
        let guid = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let wguid = wide(&guid);
        let mut ep = HKEY::default();
        if unsafe { RegOpenKeyExW(root, PCWSTR(wguid.as_ptr()), Some(0), KEY_READ, &mut ep) }.is_err() {
            continue;
        }
        let active = reg_read_dword(ep, "DeviceState").map(|s| (s & 1) != 0).unwrap_or(false);
        let mut display = None;
        if active {
            let wprops = wide("Properties");
            let mut props = HKEY::default();
            if unsafe { RegOpenKeyExW(ep, PCWSTR(wprops.as_ptr()), Some(0), KEY_READ, &mut props) }.is_ok() {
                display = reg_read_sz(props, AUDIO_ENDPOINTS_FRIENDLY_NAME_VALUE);
                let _ = unsafe { RegCloseKey(props) };
            }
        }
        let _ = unsafe { RegCloseKey(ep) };
        let Some(display_name) = display.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let canonical = lead_re.replace(&display_name, "").trim().to_string();
        if skip_re.is_match(&canonical) {
            continue;
        }
        let rank = if canonical.eq_ignore_ascii_case(AUDIO_ENDPOINTS_SHARE_CABLE_NAME) {
            0
        } else if canonical.to_ascii_lowercase().starts_with(&AUDIO_ENDPOINTS_SHARE_CABLE_NAME.to_ascii_lowercase()) {
            1
        } else if canonical.to_ascii_lowercase().starts_with(&AUDIO_ENDPOINTS_CABLE_RENDER_NAME.to_ascii_lowercase()) {
            2
        } else {
            continue;
        };
        candidates.push((rank, display_name, format!("{{0.0.0.00000000}}.{guid}")));
    }
    let _ = unsafe { RegCloseKey(root) };
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase())));
    candidates.into_iter().next().map(|(_, name, id)| (id, name))
}

pub fn shell_launch_start(exe: &Path, arguments: &str, link_path: &Path, mut log: impl FnMut(&str)) -> bool {
    if let Some(parent) = link_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let created = (|| -> Result<(), String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
            let wexe = wide_os(exe);
            link.SetPath(PCWSTR(wexe.as_ptr())).map_err(|e| e.to_string())?;
            let wargs = wide(arguments);
            link.SetArguments(PCWSTR(wargs.as_ptr())).map_err(|e| e.to_string())?;
            if let Some(dir) = exe.parent() {
                let wdir = wide_os(dir);
                link.SetWorkingDirectory(PCWSTR(wdir.as_ptr())).map_err(|e| e.to_string())?;
            }
            let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
            let wlnk = wide_os(link_path);
            pf.Save(PCWSTR(wlnk.as_ptr()), true).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    if let Err(e) = created {
        log(&format!(
            "failed to prepare the launch shortcut for {}: {e}",
            exe.file_name().and_then(|s| s.to_str()).unwrap_or("")
        ));
        return false;
    }
    let explorer = system_explorer();
    match Command::new(explorer).arg(link_path).spawn() {
        Ok(_) => true,
        Err(e) => {
            log(&format!(
                "failed to start {} through the shell: {e}",
                exe.file_name().and_then(|s| s.to_str()).unwrap_or("")
            ));
            false
        }
    }
}

pub fn system_windows_dir() -> PathBuf {
    PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()))
}

pub fn system_explorer() -> PathBuf {
    system_windows_dir().join("explorer.exe")
}

pub fn system_powercfg() -> PathBuf {
    system_windows_dir().join("System32").join("powercfg.exe")
}

pub fn system_curl() -> PathBuf {
    system_windows_dir().join("System32").join("curl.exe")
}

pub fn temp_root() -> PathBuf {
    std::env::temp_dir().join(TEMP_LAYOUT_FOLDER)
}

pub fn temp_logs() -> PathBuf {
    temp_root().join(TEMP_LAYOUT_LOGS_FOLDER)
}

pub fn temp_scratch() -> PathBuf {
    temp_root().join(TEMP_LAYOUT_SCRATCH_FOLDER)
}

pub fn valid_attempt(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn update_file(filename: &str, attempt_id: &str) -> Result<String, String> {
    if attempt_id.is_empty() {
        return Ok(filename.to_string());
    }
    if !valid_attempt(attempt_id) {
        return Err("Invalid update attempt ID.".into());
    }
    Ok(format!("{attempt_id}-{filename}"))
}

pub fn update_directory(attempt_id: &str) -> Result<PathBuf, String> {
    if !valid_attempt(attempt_id) {
        return Err("Invalid update attempt ID.".into());
    }
    Ok(temp_root().join(format!("{TEMP_LAYOUT_UPDATE_FOLDER_PREFIX}{attempt_id}")))
}

pub fn update_progress_path(attempt_id: &str) -> Result<PathBuf, String> {
    Ok(update_directory(attempt_id)?.join("progress.json"))
}

pub fn sha256_file_hex(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn video_tool_valid(path: &Path, expected_sha256: &str) -> bool {
    path.is_file()
        && sha256_file_hex(path)
            .map(|h| h.eq_ignore_ascii_case(expected_sha256))
            .unwrap_or(false)
}

pub fn video_tools_installed(dir: &Path) -> bool {
    video_tool_valid(&dir.join("ffmpeg.exe"), VIDEO_TOOLS_FFMPEG_SHA256)
        && video_tool_valid(&dir.join("ffprobe.exe"), VIDEO_TOOLS_FFPROBE_SHA256)
}

pub fn obs_exit_gate_name(pid: u32) -> String {
    format!(r"Local\OBSReplayKit-close-{pid}")
}

pub const OBS_EXIT_OPERATION_MUTEX: &str = r"Local\OBSReplayKit-runtime-update";

pub struct ObsOperationGuard(windows::Win32::Foundation::HANDLE);

impl Drop for ObsOperationGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Threading::ReleaseMutex(self.0);
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

pub fn try_take_obs_operation(timeout_ms: u32) -> Option<ObsOperationGuard> {
    let name = wide(OBS_EXIT_OPERATION_MUTEX);
    let handle = unsafe {
        windows::Win32::System::Threading::CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?
    };
    let wait = unsafe { windows::Win32::System::Threading::WaitForSingleObject(handle, timeout_ms) };
    if wait.0 == 0 || wait.0 == 0x00000080 {
        Some(ObsOperationGuard(handle))
    } else {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
        }
        None
    }
}
