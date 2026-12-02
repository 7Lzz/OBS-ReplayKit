// Win32 and COM interop for window management, job objects, processes, files, Explorer, clipboard, DPAPI, thumbnails, and icons
use crate::log;
use crate::process_args;
use crate::shared::windows_env;
use crate::shared_values::{WINDOW_LAYOUT_CLIPS_TITLE, WINDOW_LAYOUT_SETTINGS_TITLE};
use crate::state::{constants, state};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, FILETIME, GetLastError, HANDLE,
    HGLOBAL, HWND, LocalFree, LPARAM, MAX_PATH, POINT, RECT, STILL_ACTIVE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateSolidBrush,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits, GetObjectW, HBITMAP, HGDIOBJ,
    RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, SelectObject,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng,
    GUID_WICPixelFormat24bppBGR, GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows::Win32::Storage::FileSystem::{
    CreateHardLinkW, GetFullPathNameW, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_VALUE_TYPE, RegCloseKey,
    RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CreateProcessW,
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetExitCodeProcess,
    GetProcessTimes, INFINITE, OpenProcess, OpenProcessToken, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, STARTF_USESHOWWINDOW, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_LBUTTON};
use windows::Win32::UI::Shell::{
    DROPFILES, Folder2, IShellFolderViewDual, IShellItemImageFactory, IShellWindows, ITaskbarList,
    IWebBrowserApp, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY,
    ShellExecuteW, ShellWindows, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CopyIcon, DestroyIcon, EnumWindows, GCLP_HBRBACKGROUND,
    GWL_EXSTYLE, GWL_STYLE, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, HICON, HTCAPTION, HWND_NOTOPMOST, HWND_TOPMOST,
    IMAGE_ICON, IsWindow, IsWindowVisible, IsZoomed, LR_DEFAULTSIZE, LR_LOADFROMFILE, LoadImageW,
    PostMessageW, SMTO_ABORTIFHUNG, SW_HIDE, SW_MAXIMIZE, SW_RESTORE, SW_SHOWNORMAL,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SendMessageTimeoutW, SendMessageW, SetClassLongPtrW, SetForegroundWindow,
    SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow, ShowWindowAsync,
    WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_GETICON, WM_NCACTIVATE, WM_NCLBUTTONDOWN, WM_SETICON,
    WM_THEMECHANGED, WS_CAPTION, WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU,
    WS_THICKFRAME,
};
use windows::core::{BOOL, Interface, PCWSTR, PWSTR};

const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const DWMWA_USE_IMMERSIVE_DARK_MODE_PRE20H1: u32 = 19;
const DWMWCP_ROUND: i32 = 2;
const DWMWA_COLOR_DEFAULT: i32 = -1;
const DEFAULT_CAPTION_COLOR: i32 = 0x00261F1D;
const DEFAULT_BORDER_COLOR: i32 = 0x004D403C;
const DEFAULT_TEXT_COLOR: i32 = 0x00FFFFFF;

pub fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub fn from_wide_null(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    OsString::from_wide(&buf[..end]).to_string_lossy().into_owned()
}

pub fn is_admin() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

pub fn process_image_path(pid: u32) -> Option<PathBuf> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
    }
}

pub fn process_name_for_pid(pid: u32) -> Option<String> {
    process_image_path(pid).and_then(|p| {
        p.file_stem()
            .and_then(|s| s.to_str())
            .map(ToOwned::to_owned)
    })
}

pub fn process_start_time_filetime(pid: u32) -> Option<i64> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return None;
        }
        Some(((created.dwHighDateTime as i64) << 32) | (created.dwLowDateTime as i64))
    }
}

#[derive(Clone, Debug)]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name: String,
}

pub fn list_processes() -> Vec<ProcessEntry> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                out.push(ProcessEntry {
                    pid: entry.th32ProcessID,
                    parent_pid: entry.th32ParentProcessID,
                    exe_name: from_wide_null(&entry.szExeFile),
                });
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

pub fn find_obs_processes() -> Vec<(u32, PathBuf)> {
    let mut out = Vec::new();
    for p in list_processes() {
        if constants::is_obs_process_name(&p.exe_name)
            && let Some(path) = process_image_path(p.pid)
        {
            out.push((p.pid, path));
        }
    }
    out
}

pub fn obs_app_path_from_registry() -> Option<PathBuf> {
    let subkey = to_wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\obs64.exe");
    for view in [KEY_READ | KEY_WOW64_64KEY, KEY_READ | KEY_WOW64_32KEY] {
        unsafe {
            let mut key = windows::Win32::System::Registry::HKEY::default();
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(subkey.as_ptr()), Some(0), view, &mut key)
                .is_err()
            {
                continue;
            }
            let mut buf = vec![0u16; MAX_PATH as usize * 2];
            let mut bytes = (buf.len() * 2) as u32;
            let mut reg_type = REG_VALUE_TYPE(0);
            let ok = RegQueryValueExW(
                key,
                PCWSTR::null(),
                None,
                Some(&mut reg_type),
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut bytes),
            )
            .is_ok();
            let _ = RegCloseKey(key);
            if !ok || bytes < 2 {
                continue;
            }
            let s = from_wide_null(&buf[..(bytes as usize / 2)]);
            if !s.is_empty() {
                let p = PathBuf::from(&s);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

// PROCESS_QUERY_LIMITED_INFORMATION works cross-integrity-level (non-elevated helper watching an elevated OBS), unlike SYNCHRONIZE access
pub fn open_parent_for_sync(pid: u32) -> isize {
    if pid == 0 {
        return 0;
    }
    unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .map(|h| h.0 as isize)
            .unwrap_or(0)
    }
}

pub fn parent_exited(handle: isize) -> bool {
    if handle == 0 {
        return false;
    }
    unsafe {
        let mut code = 0u32;
        if GetExitCodeProcess(HANDLE(handle as *mut _), &mut code).is_err() {
            return true;
        }
        code != STILL_ACTIVE.0 as u32
    }
}

pub fn close_handle(handle: isize) {
    if handle != 0 {
        unsafe {
            let _ = CloseHandle(HANDLE(handle as *mut _));
        }
    }
}

pub fn wait_for_process_exit(pid: u32, timeout_ms: u32) -> bool {
    unsafe {
        let handle = match OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(_) => {
                // access denied means the process still exists at a higher integrity level; only a missing process counts as exited
                return GetLastError() != ERROR_ACCESS_DENIED;
            }
        };
        let wait = WaitForSingleObject(handle, timeout_ms);
        let _ = CloseHandle(handle);
        wait.0 == 0
    }
}

pub fn force_terminate_and_wait(pid: u32, timeout_ms: u32) -> bool {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) else {
            return true;
        };
        let _ = TerminateProcess(handle, 1);
        let wait = WaitForSingleObject(handle, timeout_ms);
        let _ = CloseHandle(handle);
        wait.0 == 0
    }
}

pub fn is_obs_family_process(pid: u32) -> bool {
    let Some(name) = process_name_for_pid(pid) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == "obs64" || lower == "obs" || lower.starts_with("obs-")
}

pub fn enumerate_top_level_windows() -> Vec<isize> {
    let mut list: Vec<isize> = Vec::new();
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let v = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
        v.push(hwnd.0 as isize);
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut list as *mut Vec<isize> as isize));
    }
    list
}

pub fn get_window_title(hwnd: isize) -> String {
    if hwnd == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; 512];
    let len = unsafe { GetWindowTextW(HWND(hwnd as *mut _), &mut buf) };
    if len <= 0 {
        return String::new();
    }
    OsString::from_wide(&buf[..len as usize]).to_string_lossy().into_owned()
}

pub fn is_window(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() }
}

pub fn is_window_visible(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { IsWindowVisible(HWND(hwnd as *mut _)).as_bool() }
}

pub fn window_owner_pid(hwnd: isize) -> u32 {
    if !is_window(hwnd) {
        return 0;
    }
    let mut pid = 0u32;
    let tid = unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
    if tid == 0 { 0 } else { pid }
}

pub fn obs_main_window() -> isize {
    state()
        .obs_main_window_hwnd
        .load(std::sync::atomic::Ordering::Relaxed) as isize
}

pub fn close_obs_window(hwnd: isize, pid: u32) -> bool {
    if pid == 0 || window_owner_pid(hwnd) != pid {
        return false;
    }
    unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok() }
}

pub fn window_with_title_exists(title: &str) -> bool {
    if title.is_empty() {
        return false;
    }
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        if get_window_title(hwnd).eq_ignore_ascii_case(title) {
            return true;
        }
    }
    false
}

pub fn focus_window_by_exact_title(title: &str) -> bool {
    if title.is_empty() {
        return false;
    }
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        if get_window_title(hwnd).eq_ignore_ascii_case(title) {
            return focus_hwnd(hwnd);
        }
    }
    false
}

fn with_taskbar_list<F: FnOnce(&ITaskbarList)>(f: F) {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Ok(list) = CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            && list.HrInit().is_ok()
        {
            f(&list);
        }
        if init.is_ok() {
            CoUninitialize();
        }
    }
}

pub fn add_taskbar_tab(hwnd: isize) {
    with_taskbar_list(|list| unsafe {
        let _ = list.AddTab(HWND(hwnd as *mut _));
    });
}

pub fn remove_taskbar_tab(hwnd: isize) {
    with_taskbar_list(|list| unsafe {
        let _ = list.DeleteTab(HWND(hwnd as *mut _));
    });
}

pub fn close_windows_by_title(title_prefixes: &[&str], require_owner_pid: u32, remove_tab: bool) -> i32 {
    let mut closed = 0;
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            continue;
        }
        let title_lower = title.to_ascii_lowercase();
        let matches = title_prefixes.iter().any(|p| {
            let pl = p.to_ascii_lowercase();
            title_lower == pl || title_lower.starts_with(&pl) || title_lower.ends_with(&pl)
        });
        if !matches {
            continue;
        }
        if require_owner_pid != 0 {
            let owner = window_owner_pid(hwnd);
            if owner != require_owner_pid && !is_obs_family_process(owner) {
                continue;
            }
        }
        if remove_tab {
            remove_taskbar_tab(hwnd);
        }
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        closed += 1;
    }
    closed
}

pub fn list_sign_in_windows(require_owner_pid: u32, hide_google: bool, overlay_google: bool) -> String {
    let mut google_hwnd = 0isize;
    let mut streamable_hwnd = 0isize;
    let mut entries = Vec::new();
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            continue;
        }
        if require_owner_pid != 0 {
            let owner = window_owner_pid(hwnd);
            if owner != require_owner_pid && !is_obs_family_process(owner) {
                continue;
            }
        }
        let lower = title.to_ascii_lowercase();
        let is_google =
            lower.contains("sign in - google accounts") || lower.contains("accounts.google.com");
        let is_streamable =
            lower.contains("streamable.com") || lower == "about:blank" || lower.contains("sign in");
        if !is_google && !is_streamable {
            continue;
        }
        entries.push(serde_json::json!({
            "title": title,
            "hwnd": hwnd as i64,
            "google": is_google,
            "streamable": is_streamable,
        }));
        if is_google && google_hwnd == 0 {
            google_hwnd = hwnd;
        }
        if is_streamable && streamable_hwnd == 0 {
            streamable_hwnd = hwnd;
        }
    }
    unsafe {
        if hide_google && google_hwnd != 0 {
            let _ = ShowWindow(HWND(google_hwnd as *mut _), SW_HIDE);
        }
        if overlay_google && google_hwnd != 0 && streamable_hwnd != 0 {
            let mut target = RECT::default();
            if GetWindowRect(HWND(streamable_hwnd as *mut _), &mut target).is_ok() {
                let w = (target.right - target.left).max(320);
                let h = (target.bottom - target.top).max(320);
                let _ = SetWindowPos(
                    HWND(google_hwnd as *mut _),
                    None,
                    target.left,
                    target.top,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    serde_json::Value::Array(entries).to_string()
}

pub fn load_icon_pair(icon_path: &Path) -> Option<(isize, isize)> {
    if !icon_path.is_file() {
        return None;
    }
    let wide = to_wide(&icon_path.to_string_lossy());
    unsafe {
        let small = LoadImageW(
            None,
            PCWSTR(wide.as_ptr()),
            IMAGE_ICON,
            16,
            16,
            LR_LOADFROMFILE,
        )
        .ok()
        .map(|h| h.0 as isize)
        .unwrap_or(0);
        let big = LoadImageW(
            None,
            PCWSTR(wide.as_ptr()),
            IMAGE_ICON,
            32,
            32,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        )
        .ok()
        .map(|h| h.0 as isize)
        .unwrap_or(0);
        if small == 0 && big == 0 {
            None
        } else {
            Some((small, big))
        }
    }
}

fn destroy_icon(h: isize) {
    if h != 0 {
        unsafe {
            let _ = DestroyIcon(HICON(h as *mut _));
        }
    }
}

fn send_icons(hwnd: isize, small: isize, big: isize) {
    unsafe {
        let mut res = 0usize;
        if small != 0 {
            let _ = SendMessageTimeoutW(
                HWND(hwnd as *mut _),
                WM_SETICON,
                WPARAM(0),
                LPARAM(small),
                SMTO_ABORTIFHUNG,
                1500,
                Some(&mut res),
            );
        }
        if big != 0 {
            let _ = SendMessageTimeoutW(
                HWND(hwnd as *mut _),
                WM_SETICON,
                WPARAM(1),
                LPARAM(big),
                SMTO_ABORTIFHUNG,
                1500,
                Some(&mut res),
            );
        }
    }
}

#[derive(Default)]
struct IconState {
    style_small: isize,
    style_big: isize,
    obs_captured: bool,
    obs_orig_small: isize,
    obs_orig_big: isize,
    obs_owned_small: isize,
    obs_owned_big: isize,
    rk_owned_small: isize,
    rk_owned_big: isize,
}

fn icon_state() -> &'static Mutex<IconState> {
    static ICON_STATE: OnceLock<Mutex<IconState>> = OnceLock::new();
    ICON_STATE.get_or_init(|| Mutex::new(IconState::default()))
}

// owns a stable icon pair for styled windows; WM_SETICON does not copy, so the pair stays alive until the next style replaces it
fn resolve_style_icons(icon_path: Option<&Path>) -> (isize, isize) {
    let Some(p) = icon_path.filter(|p| p.is_file()) else {
        return (0, 0);
    };
    let Some((s, b)) = load_icon_pair(p) else {
        return (0, 0);
    };
    let mut st = icon_state().lock().unwrap();
    let (old_s, old_b) = (st.style_small, st.style_big);
    st.style_small = s;
    st.style_big = b;
    if old_s != 0 && old_s != s && old_s != b {
        destroy_icon(old_s);
    }
    if old_b != 0 && old_b != s && old_b != b && old_b != old_s {
        destroy_icon(old_b);
    }
    (s, b)
}

// dark-mode DWM attrs + custom title/border/text colors + WM_SETICON, forcing a WM_THEMECHANGED -> reapply DWM attrs -> WM_NCACTIVATE toggle -> SetWindowPos(FRAMECHANGED) -> RedrawWindow sequence to defeat CEF's non-client repaint race
fn apply_window_theme_core(
    hwnd: isize,
    h16: isize,
    h32: isize,
    taskbar: bool,
    caption: i32,
    border: i32,
    text: i32,
    dark: bool,
) {
    if hwnd == 0 {
        return;
    }
    let dark_val: i32 = if dark { 1 } else { 0 };
    unsafe {
        let hw = HWND(hwnd as *mut _);
        let _ = DwmSetWindowAttribute(
            hw,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const _ as *const _,
            4,
        );
        let _ = DwmSetWindowAttribute(
            hw,
            windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(DWMWA_USE_IMMERSIVE_DARK_MODE_PRE20H1 as i32),
            &dark_val as *const _ as *const _,
            4,
        );
        let _ = DwmSetWindowAttribute(hw, DWMWA_CAPTION_COLOR, &caption as *const _ as *const _, 4);
        let _ = DwmSetWindowAttribute(hw, DWMWA_BORDER_COLOR, &border as *const _ as *const _, 4);
        let _ = DwmSetWindowAttribute(hw, DWMWA_TEXT_COLOR, &text as *const _ as *const _, 4);
        if h16 != 0 {
            let _ = SendMessageW(hw, WM_SETICON, Some(WPARAM(0)), Some(LPARAM(h16)));
        }
        if h32 != 0 {
            let _ = SendMessageW(hw, WM_SETICON, Some(WPARAM(1)), Some(LPARAM(h32)));
        }
        if taskbar {
            add_taskbar_tab(hwnd);
        }
        let _ = SendMessageW(hw, WM_THEMECHANGED, Some(WPARAM(0)), Some(LPARAM(0)));
        let _ = DwmSetWindowAttribute(
            hw,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const _ as *const _,
            4,
        );
        let _ = DwmSetWindowAttribute(hw, DWMWA_CAPTION_COLOR, &caption as *const _ as *const _, 4);
        let _ = DwmSetWindowAttribute(hw, DWMWA_BORDER_COLOR, &border as *const _ as *const _, 4);
        let _ = DwmSetWindowAttribute(hw, DWMWA_TEXT_COLOR, &text as *const _ as *const _, 4);
        let _ = SendMessageW(hw, WM_NCACTIVATE, Some(WPARAM(0)), Some(LPARAM(0)));
        let _ = SendMessageW(hw, WM_NCACTIVATE, Some(WPARAM(1)), Some(LPARAM(0)));
        let _ = SetWindowPos(
            hw,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        let _ = RedrawWindow(Some(hw), None, None, RDW_INVALIDATE | RDW_UPDATENOW | RDW_FRAME);
    }
}

pub fn apply_window_theme_colors(
    hwnd: isize,
    icon_path: Option<&Path>,
    taskbar: bool,
    caption: i32,
    border: i32,
    text: i32,
    dark: bool,
) {
    if hwnd == 0 {
        return;
    }
    let (h16, h32) = resolve_style_icons(icon_path);
    apply_window_theme_core(hwnd, h16, h32, taskbar, caption, border, text, dark);
}

pub fn apply_window_theme(hwnd: isize, icon_path: Option<&Path>, taskbar: bool) {
    let (caption, border, text, dark) = crate::hooks::window_theme_colors()
        .unwrap_or((DEFAULT_CAPTION_COLOR, DEFAULT_BORDER_COLOR, DEFAULT_TEXT_COLOR, true));
    apply_window_theme_colors(hwnd, icon_path, taskbar, caption, border, text, dark);
}

// styles the visible OBS-family windows whose title contains needle and returns how many matched
pub fn style_window(needle: &str, icon_path: Option<&Path>, taskbar: bool) -> i32 {
    let needle_lower = needle.to_ascii_lowercase();
    let (caption, border, text, dark) = crate::hooks::window_theme_colors()
        .unwrap_or((DEFAULT_CAPTION_COLOR, DEFAULT_BORDER_COLOR, DEFAULT_TEXT_COLOR, true));
    let (h16, h32) = resolve_style_icons(icon_path);
    let mut matched = 0;
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() || !title.to_ascii_lowercase().contains(&needle_lower) {
            continue;
        }
        apply_window_theme_core(hwnd, h16, h32, taskbar, caption, border, text, dark);
        matched += 1;
    }
    matched
}

fn sign_in_styled_titles() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn style_sign_in_windows(icon_path: Option<&Path>) {
    let mut pending = Vec::new();
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            continue;
        }
        let lower = title.to_ascii_lowercase();
        if !lower.contains("streamable")
            && !lower.contains("accounts.google.com")
            && !lower.contains("google accounts")
        {
            continue;
        }
        let mut set = sign_in_styled_titles().lock().unwrap();
        if set.insert(lower) {
            pending.push(title);
        }
    }
    for t in pending {
        style_window(&t, icon_path, true);
    }
}

pub fn reset_sign_in_window_style_cache() {
    sign_in_styled_titles().lock().unwrap().clear();
}

pub fn set_obs_window_icon(obs_main_hwnd: isize, icon_path: &str) {
    if !is_window(obs_main_hwnd) {
        return;
    }
    let mut st = icon_state().lock().unwrap();
    if !st.obs_captured {
        unsafe {
            st.obs_orig_small =
                SendMessageW(HWND(obs_main_hwnd as *mut _), WM_GETICON, Some(WPARAM(0)), Some(LPARAM(0))).0;
            st.obs_orig_big =
                SendMessageW(HWND(obs_main_hwnd as *mut _), WM_GETICON, Some(WPARAM(1)), Some(LPARAM(0))).0;
        }
        st.obs_captured = true;
    }
    let loaded = if icon_path.is_empty() {
        None
    } else {
        load_icon_pair(Path::new(icon_path))
    };
    let (small, big, custom) = match loaded {
        Some((s, b)) => {
            let use_s = if s != 0 { s } else { b };
            let use_b = if b != 0 { b } else { s };
            send_icons(obs_main_hwnd, use_s, use_b);
            (s, b, true)
        }
        None => {
            send_icons(obs_main_hwnd, st.obs_orig_small, st.obs_orig_big);
            (0, 0, false)
        }
    };
    let (old_s, old_b) = (st.obs_owned_small, st.obs_owned_big);
    st.obs_owned_small = if custom { small } else { 0 };
    st.obs_owned_big = if custom { big } else { 0 };
    if old_s != 0 && old_s != small && old_s != big {
        destroy_icon(old_s);
    }
    if old_b != 0 && old_b != small && old_b != big && old_b != old_s {
        destroy_icon(old_b);
    }
}

pub fn find_replaykit_settings_window() -> isize {
    let needle = WINDOW_LAYOUT_SETTINGS_TITLE.to_ascii_lowercase();
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        if get_window_title(hwnd).to_ascii_lowercase().contains(&needle) {
            return hwnd;
        }
    }
    0
}

pub fn set_replaykit_window_icons(icon_path: &str) {
    let mut st = icon_state().lock().unwrap();
    let loaded = if !icon_path.is_empty() {
        load_icon_pair(Path::new(icon_path))
    } else {
        None
    }
    .or_else(|| load_icon_pair(&constants::obs_icon_path()));
    let Some((small, big)) = loaded else {
        return;
    };
    let use_s = if small != 0 { small } else { big };
    let use_b = if big != 0 { big } else { small };
    let mut hit = 0;
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() || !title.to_ascii_lowercase().contains("replaykit") {
            continue;
        }
        if title.eq_ignore_ascii_case(WINDOW_LAYOUT_CLIPS_TITLE)
            || title.eq_ignore_ascii_case(WINDOW_LAYOUT_SETTINGS_TITLE)
        {
            continue;
        }
        send_icons(hwnd, use_s, use_b);
        hit += 1;
    }
    let (old_s, old_b) = (st.rk_owned_small, st.rk_owned_big);
    st.rk_owned_small = if hit > 0 { small } else { 0 };
    st.rk_owned_big = if hit > 0 { big } else { 0 };
    if old_s != 0 && old_s != small && old_s != big {
        destroy_icon(old_s);
    }
    if old_b != 0 && old_b != small && old_b != big && old_b != old_s {
        destroy_icon(old_b);
    }
    if hit == 0 {
        destroy_icon(small);
        if big != small {
            destroy_icon(big);
        }
    }
}

pub fn focus_hwnd(hwnd: isize) -> bool {
    if !is_window(hwnd) {
        return false;
    }
    unsafe {
        let hw = HWND(hwnd as *mut _);
        if IsZoomed(hw).as_bool() {
            let _ = ShowWindowAsync(hw, SW_RESTORE);
        } else {
            let _ = ShowWindow(hw, SW_RESTORE);
        }
        let cur_thread = GetCurrentThreadId();
        let fg = GetForegroundWindow();
        let fg_thread = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let attached = fg_thread != 0
            && fg_thread != cur_thread
            && AttachThreadInput(cur_thread, fg_thread, true).as_bool();
        let topmost = (GetWindowLongPtrW(hw, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
        let _ = BringWindowToTop(hw);
        let _ = SetWindowPos(hw, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        if !topmost {
            let _ = SetWindowPos(hw, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        }
        let _ = SetForegroundWindow(hw);
        if attached {
            let _ = AttachThreadInput(cur_thread, fg_thread, false);
        }
        GetForegroundWindow() == hw
    }
}

pub fn raise_own_dialog(title_contains: &str, timeout_ms: u64) {
    let my_pid = unsafe { GetCurrentProcessId() };
    let needle = title_contains.to_ascii_lowercase();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut attempts = 0;
    while Instant::now() < deadline && attempts < 6 {
        let mut dlg = 0isize;
        for hwnd in enumerate_top_level_windows() {
            if !is_window_visible(hwnd) {
                continue;
            }
            if window_owner_pid(hwnd) != my_pid {
                continue;
            }
            if get_window_title(hwnd).to_ascii_lowercase().contains(&needle) {
                dlg = hwnd;
                break;
            }
        }
        if dlg != 0 {
            attempts += 1;
            if focus_hwnd(dlg) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(70));
    }
}

pub fn find_obs_window(needle: &str) -> isize {
    let lower = needle.to_ascii_lowercase();
    let prefix = format!("{lower} ");
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            continue;
        }
        let tl = title.to_ascii_lowercase();
        if tl == lower || tl.starts_with(&prefix) || tl.contains(&lower) {
            return hwnd;
        }
    }
    0
}

pub fn focus_window(needle: &str) -> bool {
    let hwnd = find_obs_window(needle);
    hwnd != 0 && focus_hwnd(hwnd)
}

#[derive(Clone)]
struct FullscreenState {
    rect: RECT,
    style: isize,
    ex_style: isize,
    was_maximized: bool,
}

fn fullscreen_windows() -> &'static Mutex<HashMap<i64, FullscreenState>> {
    static MAP: OnceLock<Mutex<HashMap<i64, FullscreenState>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn enter_obs_window_fullscreen(needle: &str) -> bool {
    let hwnd = find_obs_window(needle);
    if hwnd == 0 {
        return false;
    }
    let hw = HWND(hwnd as *mut _);
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hw, &mut rect) }.is_err() {
        return false;
    }
    let Some(monitor) = windows_env::nearest_monitor_for_hwnd(hw) else {
        return false;
    };
    {
        let mut map = fullscreen_windows().lock().unwrap();
        map.entry(hwnd as i64).or_insert_with(|| FullscreenState {
            rect,
            style: unsafe { GetWindowLongPtrW(hw, GWL_STYLE) },
            ex_style: unsafe { GetWindowLongPtrW(hw, GWL_EXSTYLE) },
            was_maximized: unsafe { IsZoomed(hw).as_bool() },
        });
    }
    let mut style = unsafe { GetWindowLongPtrW(hw, GWL_STYLE) };
    let strip = (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0 | WS_SYSMENU.0) as isize;
    style &= !strip;
    unsafe {
        SetWindowLongPtrW(hw, GWL_STYLE, style);
        SetWindowPos(
            hw,
            None,
            monitor.bounds.left(),
            monitor.bounds.top(),
            monitor.bounds.width,
            monitor.bounds.height,
            SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        )
        .is_ok()
    }
}

pub fn exit_obs_window_fullscreen(needle: &str) -> bool {
    let hwnd = find_obs_window(needle);
    if hwnd == 0 {
        return false;
    }
    let st = {
        let mut map = fullscreen_windows().lock().unwrap();
        map.remove(&(hwnd as i64))
    };
    let Some(st) = st else {
        return false;
    };
    let hw = HWND(hwnd as *mut _);
    unsafe {
        SetWindowLongPtrW(hw, GWL_STYLE, st.style);
        SetWindowLongPtrW(hw, GWL_EXSTYLE, st.ex_style);
        if st.was_maximized {
            let _ = ShowWindow(hw, SW_MAXIMIZE);
            return true;
        }
        SetWindowPos(
            hw,
            None,
            st.rect.left,
            st.rect.top,
            st.rect.right - st.rect.left,
            st.rect.bottom - st.rect.top,
            SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        )
        .is_ok()
    }
}

pub fn exclude_from_capture(hwnd: isize) -> bool {
    hwnd != 0
        && unsafe { SetWindowDisplayAffinity(HWND(hwnd as *mut _), WDA_EXCLUDEFROMCAPTURE).is_ok() }
}

pub fn enable_dwm_rounding(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hw = HWND(hwnd as *mut _);
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hw,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &round as *const _ as *const _,
            4,
        );
        let border = DWMWA_COLOR_DEFAULT;
        let _ = DwmSetWindowAttribute(hw, DWMWA_BORDER_COLOR, &border as *const _ as *const _, 4);
    }
}

pub fn start_window_drag(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = ReleaseCapture();
        let _ = SendMessageW(
            HWND(hwnd as *mut _),
            WM_NCLBUTTONDOWN,
            Some(WPARAM(HTCAPTION as usize)),
            Some(LPARAM(0)),
        );
    }
}

fn get_window_dpi_scale(hwnd: isize) -> f64 {
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(HWND(hwnd as *mut _)) };
    if dpi > 0 { dpi as f64 / 96.0 } else { 1.0 }
}

pub fn obs_main_resizable() -> bool {
    let hwnd = obs_main_window();
    if !is_window(hwnd) {
        return false;
    }
    let hw = HWND(hwnd as *mut _);
    let mut rect = RECT::default();
    if unsafe { IsZoomed(hw).as_bool() } || unsafe { GetWindowRect(hw, &mut rect) }.is_err() {
        return false;
    }
    let Some(monitor) = windows_env::nearest_monitor_for_hwnd(hw) else {
        return false;
    };
    if rect.left <= monitor.bounds.left()
        && rect.top <= monitor.bounds.top()
        && rect.right >= monitor.bounds.right()
        && rect.bottom >= monitor.bounds.bottom()
    {
        return false;
    }
    true
}

fn resize_tracking() -> &'static Mutex<HashSet<i64>> {
    static SET: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn prime_resize_background(hwnd: isize) {
    static PRIMED: AtomicBool = AtomicBool::new(false);
    if PRIMED.swap(true, Ordering::SeqCst) {
        return;
    }
    let bg = crate::hooks::window_bg_colorref().unwrap_or(DEFAULT_CAPTION_COLOR);
    unsafe {
        let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(bg as u32));
        SetClassLongPtrW(HWND(hwnd as *mut _), GCLP_HBRBACKGROUND, brush.0 as isize);
    }
}

// spawns a background thread that polls GetAsyncKeyState(VK_LBUTTON) every 15ms (~66fps) and live-SetWindowPoses while the button stays down, clamped to [min, max] (logical pixels, scaled by window DPI); the corner tracks the cursor at the grab offset so the window never jumps. deliberately not message-based (WM_NCLBUTTONDOWN) due to cross-process timing races.
pub fn begin_resize_window(needle: &str, min_w: i32, min_h: i32, max_w: i32, max_h: i32) -> bool {
    let hwnd = find_obs_window(needle);
    if hwnd == 0 {
        return false;
    }
    let key = hwnd as i64;
    {
        let mut set = resize_tracking().lock().unwrap();
        if !set.insert(key) {
            return true;
        }
    }
    prime_resize_background(hwnd);
    let scale = get_window_dpi_scale(hwnd);
    let min_w = (min_w as f64 * scale).round() as i32;
    let min_h = (min_h as f64 * scale).round() as i32;
    let max_w = (max_w as f64 * scale).round() as i32;
    let max_h = (max_h as f64 * scale).round() as i32;
    let mut grab = POINT::default();
    let mut grab_rect = RECT::default();
    unsafe {
        let _ = GetCursorPos(&mut grab);
        let _ = GetWindowRect(HWND(hwnd as *mut _), &mut grab_rect);
    }
    let grab_dx = grab_rect.right - grab.x;
    let grab_dy = grab_rect.bottom - grab.y;
    std::thread::spawn(move || {
        let hw = HWND(hwnd as *mut _);
        while (unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } & (0x8000u16 as i16)) != 0 {
            if !is_window(hwnd) {
                break;
            }
            let mut cursor = POINT::default();
            let mut rect = RECT::default();
            unsafe {
                let _ = GetCursorPos(&mut cursor);
                let _ = GetWindowRect(hw, &mut rect);
            }
            let w = (cursor.x + grab_dx - rect.left).clamp(min_w, max_w);
            let h = (cursor.y + grab_dy - rect.top).clamp(min_h, max_h);
            unsafe {
                let _ = SetWindowPos(hw, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        resize_tracking().lock().unwrap().remove(&key);
    });
    true
}

pub fn create_kill_on_close_job() -> isize {
    unsafe {
        let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) else {
            return 0;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let _ = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        let _ = AssignProcessToJobObject(job, GetCurrentProcess());
        job.0 as isize
    }
}

fn start_detached_handle(command_line: &str, working_dir: Option<&Path>) -> Option<(HANDLE, u32)> {
    let mut cmd_wide = to_wide(command_line);
    let cwd_wide = working_dir.map(|p| to_wide(&p.to_string_lossy()));
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_HIDE.0 as u16,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW.0 | CREATE_BREAKAWAY_FROM_JOB.0),
            None,
            cwd_wide
                .as_ref()
                .map(|w| PCWSTR(w.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            &si,
            &mut pi,
        )
        .is_ok()
    };
    if !ok {
        return None;
    }
    unsafe {
        let _ = CloseHandle(pi.hThread);
    }
    Some((pi.hProcess, pi.dwProcessId))
}

pub fn spawn_detached(command_line: &str, working_dir: Option<&Path>) -> u32 {
    match start_detached_handle(command_line, working_dir) {
        Some((h, pid)) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            pid
        }
        None => 0,
    }
}

pub fn run_detached(command_line: &str, working_dir: Option<&Path>) -> Option<u32> {
    let (h, _) = start_detached_handle(command_line, working_dir)?;
    unsafe {
        let wait = WaitForSingleObject(h, INFINITE);
        let mut code = 0u32;
        let ok = wait.0 == 0 && GetExitCodeProcess(h, &mut code).is_ok();
        let _ = CloseHandle(h);
        if ok { Some(code) } else { None }
    }
}

pub fn move_file_replace(src: &Path, dest: &Path) -> io::Result<()> {
    let src_w = to_wide(&src.to_string_lossy());
    let dest_w = to_wide(&dest.to_string_lossy());
    let start = Instant::now();
    for attempt in 1u32.. {
        let ok = unsafe {
            MoveFileExW(
                PCWSTR(src_w.as_ptr()),
                PCWSTR(dest_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING,
            )
            .is_ok()
        };
        if ok {
            if attempt > 1 {
                let name = dest.file_name().and_then(|s| s.to_str()).unwrap_or("");
                log::write(&format!(
                    "MoveFileReplace: {name} was busy, replaced on attempt {attempt} after {} ms",
                    start.elapsed().as_millis()
                ));
            }
            return Ok(());
        }
        let err = unsafe { GetLastError() };
        if (err != ERROR_ACCESS_DENIED && err != ERROR_SHARING_VIOLATION)
            || start.elapsed() >= Duration::from_millis(250)
        {
            return Err(io::Error::from_raw_os_error(err.0 as i32));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    unreachable!()
}

pub fn create_hard_link(new_link: &Path, existing: &Path) -> io::Result<()> {
    let link_w = to_wide(&new_link.to_string_lossy());
    let existing_w = to_wide(&existing.to_string_lossy());
    unsafe {
        CreateHardLinkW(PCWSTR(link_w.as_ptr()), PCWSTR(existing_w.as_ptr()), None)
            .map_err(|e| io::Error::from_raw_os_error(e.code().0))
    }
}

pub fn shell_open(target: &str, args: Option<&str>, workdir: Option<&Path>) -> bool {
    let op = to_wide("open");
    let file = to_wide(target);
    let params = args.map(to_wide);
    let dir = workdir.map(|d| to_wide(&d.to_string_lossy()));
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(file.as_ptr()),
            params.as_ref().map(|p| PCWSTR(p.as_ptr())).unwrap_or(PCWSTR::null()),
            dir.as_ref().map(|d| PCWSTR(d.as_ptr())).unwrap_or(PCWSTR::null()),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

fn full_path_for_compare(path: &str) -> Option<String> {
    if path.trim().is_empty() {
        return None;
    }
    let wide = to_wide(path);
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetFullPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf), None) };
    if len == 0 {
        return None;
    }
    let out = if (len as usize) < buf.len() {
        from_wide_null(&buf[..len as usize])
    } else {
        let mut big = vec![0u16; len as usize + 1];
        let len2 = unsafe { GetFullPathNameW(PCWSTR(wide.as_ptr()), Some(&mut big), None) };
        if len2 == 0 || (len2 as usize) >= big.len() {
            return None;
        }
        from_wide_null(&big[..len2 as usize])
    };
    Some(out.trim_end_matches(['\\', '/']).to_string())
}

fn file_url_to_local_path(loc: &str) -> Option<String> {
    if loc.len() < 5 || !loc[..5].eq_ignore_ascii_case("file:") {
        return None;
    }
    let rest = &loc[5..];
    let decoded = urlencoding::decode(rest)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| rest.to_string());
    if let Some(drive) = decoded.strip_prefix("///") {
        Some(drive.replace('/', "\\"))
    } else if let Some(unc) = decoded.strip_prefix("//") {
        Some(format!("\\\\{}", unc.replace('/', "\\")))
    } else {
        Some(decoded.replace('/', "\\"))
    }
}

// find an already-open File Explorer window showing target_path via ShellWindows so opening a folder raises the existing window instead of stacking duplicates
pub fn get_explorer_hwnd_for_path(target_path: &Path) -> isize {
    let Some(full) = full_path_for_compare(&target_path.to_string_lossy()) else {
        return 0;
    };
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let found = get_explorer_hwnd_inner(&full);
    if init.is_ok() {
        unsafe { CoUninitialize() };
    }
    found
}

fn shell_folder_view_path(browser: &IWebBrowserApp) -> Option<String> {
    let doc = unsafe { browser.Document() }.ok()?;
    let view = doc.cast::<IShellFolderViewDual>().ok()?;
    let folder = unsafe { view.Folder() }.ok()?;
    let folder2 = folder.cast::<Folder2>().ok()?;
    let item = unsafe { folder2.Self_() }.ok()?;
    let path = unsafe { item.Path() }.ok()?;
    Some(path.to_string())
}

fn get_explorer_hwnd_inner(full: &str) -> isize {
    let Ok(windows) = (unsafe { CoCreateInstance::<_, IShellWindows>(&ShellWindows, None, CLSCTX_ALL) }) else {
        return 0;
    };
    let Ok(count) = (unsafe { windows.Count() }) else {
        return 0;
    };
    for i in 0..count {
        let mut var = VARIANT::default();
        unsafe {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_I4;
            inner.Anonymous.lVal = i;
        }
        let Ok(disp) = (unsafe { windows.Item(&var) }) else {
            continue;
        };
        let Ok(browser) = disp.cast::<IWebBrowserApp>() else {
            continue;
        };
        let win_path = unsafe { browser.LocationURL() }
            .ok()
            .map(|b| b.to_string())
            .and_then(|u| file_url_to_local_path(&u))
            .or_else(|| shell_folder_view_path(&browser));
        let Some(here) = win_path.as_deref().and_then(full_path_for_compare) else {
            continue;
        };
        if here.eq_ignore_ascii_case(full)
            && let Ok(hwnd) = unsafe { browser.HWND() }
            && hwnd.0 != 0
        {
            return hwnd.0;
        }
    }
    0
}

// shows a file in Explorer: a window that already has its folder open is raised, else the folder opens with the file selected
pub fn reveal_in_explorer(full: &Path) -> bool {
    if let Some(parent) = full.parent() {
        let existing = get_explorer_hwnd_for_path(parent);
        if existing != 0 {
            let _ = focus_hwnd(existing);
            return true;
        }
    }
    // explorer.exe /select,"<path>" opens the containing folder with the file highlighted; arguments must be one raw string because Explorer parses /select,<rest> as a unit
    let arg = format!("/select,{}", process_args::quote(&full.to_string_lossy()));
    Command::new(windows_env::system_explorer())
        .raw_arg(&arg)
        .spawn()
        .is_ok()
}

pub fn open_folder_in_explorer(folder: &Path) -> bool {
    let existing = get_explorer_hwnd_for_path(folder);
    if existing != 0 {
        let _ = focus_hwnd(existing);
        return true;
    }
    let arg = process_args::quote(&folder.to_string_lossy());
    Command::new(windows_env::system_explorer())
        .raw_arg(&arg)
        .spawn()
        .is_ok()
}

use std::os::windows::process::CommandExt;

pub fn clipboard_set_text(text: &str) -> bool {
    let wide = to_wide(text);
    let byte_len = wide.len() * 2;
    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let ok = if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
            let ptr = GlobalLock(hmem);
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, byte_len);
                let _ = GlobalUnlock(hmem);
                SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_ok()
            } else {
                false
            }
        } else {
            false
        };
        let _ = CloseClipboard();
        ok
    }
}

pub fn clipboard_get_text() -> Option<String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let result = GetClipboardData(CF_UNICODETEXT).ok().and_then(|h| {
            let ptr = GlobalLock(HGLOBAL(h.0)) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let s = OsString::from_wide(std::slice::from_raw_parts(ptr, len))
                .to_string_lossy()
                .into_owned();
            let _ = GlobalUnlock(HGLOBAL(h.0));
            Some(s)
        });
        let _ = CloseClipboard();
        result
    }
}

pub fn clipboard_set_file_drop(paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let mut wide_files: Vec<u16> = Vec::new();
    for p in paths {
        wide_files.extend(p.as_os_str().encode_wide());
        wide_files.push(0);
    }
    wide_files.push(0);
    let header_size = std::mem::size_of::<DROPFILES>();
    let total = header_size + wide_files.len() * 2;
    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let ok = if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total) {
            let ptr = GlobalLock(hmem) as *mut u8;
            if !ptr.is_null() {
                let df = DROPFILES {
                    pFiles: header_size as u32,
                    pt: POINT { x: 0, y: 0 },
                    fNC: BOOL(0),
                    fWide: BOOL(1),
                };
                std::ptr::write(ptr as *mut DROPFILES, df);
                std::ptr::copy_nonoverlapping(
                    wide_files.as_ptr() as *const u8,
                    ptr.add(header_size),
                    wide_files.len() * 2,
                );
                let _ = GlobalUnlock(hmem);
                SetClipboardData(CF_HDROP, Some(HANDLE(hmem.0))).is_ok()
            } else {
                false
            }
        } else {
            false
        };
        let _ = CloseClipboard();
        ok
    }
}

pub fn dpapi_protect(plain: &[u8]) -> io::Result<Vec<u8>> {
    unsafe {
        let mut inp = CRYPT_INTEGER_BLOB {
            cbData: plain.len() as u32,
            pbData: plain.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB::default();
        CryptProtectData(&mut inp, PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let slice = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(out.pbData as *mut _)));
        Ok(slice)
    }
}

pub fn dpapi_unprotect(cipher: &[u8]) -> io::Result<Vec<u8>> {
    unsafe {
        let mut inp = CRYPT_INTEGER_BLOB {
            cbData: cipher.len() as u32,
            pbData: cipher.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB::default();
        CryptUnprotectData(&mut inp, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let slice = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(out.pbData as *mut _)));
        Ok(slice)
    }
}

pub fn trim_working_set() {
    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

// 480x270 jpeg (quality 86) via shell thumbnail handler + wic, letterboxed on black
pub fn save_shell_thumbnail(src: &Path, dst: &Path) -> io::Result<()> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = save_shell_thumbnail_inner(src, dst);
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

unsafe fn save_shell_thumbnail_inner(src: &Path, dst: &Path) -> io::Result<()> {
    let src_w = to_wide(&src.to_string_lossy());
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(PCWSTR(src_w.as_ptr()), None) }
            .map_err(|e| io::Error::other(e.to_string()))?;
    let hbmp: HBITMAP = unsafe {
        factory.GetImage(
            windows::Win32::Foundation::SIZE { cx: 480, cy: 270 },
            SIIGBF_BIGGERSIZEOK | SIIGBF_THUMBNAILONLY,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))?;

    let result = (|| -> io::Result<()> {
        let mut bm = BITMAP::default();
        if unsafe {
            GetObjectW(
                HGDIOBJ(hbmp.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _),
            )
        } == 0
        {
            return Err(io::Error::other("GetObjectW failed"));
        }
        let sw = bm.bmWidth.max(1) as usize;
        let sh = bm.bmHeight.unsigned_abs().max(1) as usize;
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: sw as i32,
            biHeight: -(sh as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut src_bgra = vec![0u8; sw * sh * 4];
        let hdc = unsafe { CreateCompatibleDC(None) };
        let old = unsafe { SelectObject(hdc, HGDIOBJ(hbmp.0)) };
        let lines = unsafe {
            GetDIBits(
                hdc,
                hbmp,
                0,
                sh as u32,
                Some(src_bgra.as_mut_ptr() as *mut _),
                &mut bi,
                DIB_RGB_COLORS,
            )
        };
        unsafe {
            SelectObject(hdc, old);
            let _ = DeleteDC(hdc);
        }
        if lines == 0 {
            return Err(io::Error::other("GetDIBits failed"));
        }

        // letterbox onto 480x270 black canvas using bilinear sampling
        const CW: usize = 480;
        const CH: usize = 270;
        let mut canvas = vec![0u8; CW * CH * 4];
        for px in canvas.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let scale = (CW as f64 / sw as f64).min(CH as f64 / sh as f64);
        let dw = ((sw as f64 * scale).round() as usize).clamp(1, CW);
        let dh = ((sh as f64 * scale).round() as usize).clamp(1, CH);
        let ox = (CW - dw) / 2;
        let oy = (CH - dh) / 2;
        for y in 0..dh {
            let sy = ((y as f64 + 0.5) * sh as f64 / dh as f64 - 0.5).clamp(0.0, (sh - 1) as f64);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(sh - 1);
            let fy = sy - y0 as f64;
            for x in 0..dw {
                let sx = ((x as f64 + 0.5) * sw as f64 / dw as f64 - 0.5).clamp(0.0, (sw - 1) as f64);
                let x0 = sx.floor() as usize;
                let x1 = (x0 + 1).min(sw - 1);
                let fx = sx - x0 as f64;
                let dst_i = ((oy + y) * CW + (ox + x)) * 4;
                for c in 0..3 {
                    let p00 = src_bgra[(y0 * sw + x0) * 4 + c] as f64;
                    let p10 = src_bgra[(y0 * sw + x1) * 4 + c] as f64;
                    let p01 = src_bgra[(y1 * sw + x0) * 4 + c] as f64;
                    let p11 = src_bgra[(y1 * sw + x1) * 4 + c] as f64;
                    let top = p00 + (p10 - p00) * fx;
                    let bot = p01 + (p11 - p01) * fx;
                    canvas[dst_i + c] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
                }
                canvas[dst_i + 3] = 255;
            }
        }
        encode_bgra_wic(&canvas, CW as u32, CH as u32, dst, true)
    })();

    unsafe {
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
    }
    result
}

// writes top-down 32bpp BGRA rows into an encoder frame; SetPixelFormat swaps in the format the encoder takes (24 bit BGR for JPEG, which has no alpha), so the rows are converted to it and any other format is refused
pub fn write_bgra_frame(frame: &IWICBitmapFrameEncode, w: u32, h: u32, stride: u32, bgra: &[u8]) -> io::Result<()> {
    let mut pf = GUID_WICPixelFormat32bppBGRA;
    unsafe { frame.SetPixelFormat(&mut pf) }.map_err(|e| io::Error::other(e.to_string()))?;
    if pf == GUID_WICPixelFormat32bppBGRA {
        return unsafe { frame.WritePixels(h, stride, bgra) }.map_err(|e| io::Error::other(e.to_string()));
    }
    if pf != GUID_WICPixelFormat24bppBGR {
        return Err(io::Error::other("WIC encoder wants an unsupported pixel format"));
    }
    let (w, h, stride) = (w as usize, h as usize, stride as usize);
    if stride < w * 4 || bgra.len() < stride * h.saturating_sub(1) + w * 4 {
        return Err(io::Error::other("BGRA buffer is smaller than its frame"));
    }
    let mut bgr = Vec::with_capacity(w * h * 3);
    for row in 0..h {
        for px in bgra[row * stride..row * stride + w * 4].chunks_exact(4) {
            bgr.extend_from_slice(&px[..3]);
        }
    }
    unsafe { frame.WritePixels(h as u32, (w * 3) as u32, &bgr) }.map_err(|e| io::Error::other(e.to_string()))
}

// encodes top-down 32bpp BGRA pixels to JPEG or PNG via WIC
pub fn encode_bgra_wic(bgra: &[u8], w: u32, h: u32, dst: &Path, jpeg: bool) -> io::Result<()> {
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| io::Error::other(e.to_string()))?;
        let stream = wic
            .CreateStream()
            .map_err(|e| io::Error::other(e.to_string()))?;
        let dst_w = to_wide(&dst.to_string_lossy());
        stream
            .InitializeFromFilename(PCWSTR(dst_w.as_ptr()), 0x40000000) // GENERIC_WRITE
            .map_err(|e| io::Error::other(e.to_string()))?;
        let format = if jpeg {
            &GUID_ContainerFormatJpeg
        } else {
            &GUID_ContainerFormatPng
        };
        let encoder = wic
            .CreateEncoder(format, std::ptr::null())
            .map_err(|e| io::Error::other(e.to_string()))?;
        encoder
            .Initialize(&stream, windows::Win32::Graphics::Imaging::WICBitmapEncoderNoCache)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let mut frame: Option<IWICBitmapFrameEncode> = None;
        let mut bag = None;
        encoder
            .CreateNewFrame(&mut frame, &mut bag)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let frame = frame.ok_or_else(|| io::Error::other("CreateNewFrame returned null"))?;
        frame
            .Initialize(bag.as_ref())
            .map_err(|e| io::Error::other(e.to_string()))?;
        frame
            .SetSize(w, h)
            .map_err(|e| io::Error::other(e.to_string()))?;
        write_bgra_frame(&frame, w, h, w * 4, bgra)?;
        frame.Commit().map_err(|e| io::Error::other(e.to_string()))?;
        encoder
            .Commit()
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(())
    }
}

// converts png/jpg/bmp/ico to multi-resolution .ico (16..64 bmp dib, 128/256 png) using wic
pub fn convert_image_to_ico(src_path: &Path, dest_path: &Path) -> io::Result<()> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = convert_image_to_ico_inner(src_path, dest_path);
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

unsafe fn convert_image_to_ico_inner(src_path: &Path, dest_path: &Path) -> io::Result<()> {
    let wic: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| io::Error::other(e.to_string()))?;
    let src_w = to_wide(&src_path.to_string_lossy());
    let decoder = unsafe {
        wic.CreateDecoderFromFilename(
            PCWSTR(src_w.as_ptr()),
            None,
            windows::Win32::Foundation::GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))?;
    let frame0 = unsafe { decoder.GetFrame(0) }.map_err(|e| io::Error::other(e.to_string()))?;
    let sizes: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];
    let mut frames: Vec<Vec<u8>> = Vec::with_capacity(sizes.len());

    for sz in sizes {
        let scaler = unsafe { wic.CreateBitmapScaler() }.map_err(|e| io::Error::other(e.to_string()))?;
        unsafe { scaler.Initialize(&frame0, sz, sz, WICBitmapInterpolationModeFant) }
            .map_err(|e| io::Error::other(e.to_string()))?;
        let conv = unsafe { wic.CreateFormatConverter() }.map_err(|e| io::Error::other(e.to_string()))?;
        unsafe {
            conv.Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
        }
        .map_err(|e| io::Error::other(e.to_string()))?;
        let stride = sz * 4;
        let mut pixels = vec![0u8; (stride * sz) as usize];
        unsafe { conv.CopyPixels(std::ptr::null(), stride, &mut pixels) }
            .map_err(|e| io::Error::other(e.to_string()))?;

        if sz >= 128 {
            // encode png via temp file in scratch dir
            let tmp = constants::scratch_dir().join(format!("ico_{}_{}.png", uuid::Uuid::new_v4().simple(), sz));
            let _ = std::fs::create_dir_all(constants::scratch_dir());
            encode_bgra_wic(&pixels, sz, sz, &tmp, false)?;
            let bytes = std::fs::read(&tmp)?;
            let _ = std::fs::remove_file(&tmp);
            frames.push(bytes);
        } else {
            frames.push(ico_bmp_frame(&pixels, sz));
        }
    }

    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = (6 + 16 * sizes.len()) as u32;
    for (i, &sz) in sizes.iter().enumerate() {
        let dim = if sz >= 256 { 0u8 } else { sz as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(frames[i].len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += frames[i].len() as u32;
    }
    for f in frames {
        out.extend_from_slice(&f);
    }
    if let Some(p) = dest_path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    std::fs::write(dest_path, out)
}

fn ico_bmp_frame(top_down_bgra: &[u8], sz: u32) -> Vec<u8> {
    let w = sz as usize;
    let h = sz as usize;
    let mask_stride = w.div_ceil(32) * 4;
    let mut out = Vec::with_capacity(40 + w * h * 4 + mask_stride * h);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(sz as i32).to_le_bytes());
    out.extend_from_slice(&((sz * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        out.extend_from_slice(&top_down_bgra[y * w * 4..(y + 1) * w * 4]);
    }
    out.resize(out.len() + mask_stride * h, 0);
    out
}

pub fn run_hidden_output(exe: &Path, args: &[&str]) -> io::Result<std::process::Output> {
    Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .output()
}

pub fn copy_icon_handle(h: isize) -> isize {
    if h == 0 {
        return 0;
    }
    unsafe { CopyIcon(HICON(h as *mut _)).map(|i| i.0 as isize).unwrap_or(0) }
}

// the version a program carries in its version resource, as major.minor.build.revision from its fixed file info
pub fn exe_file_version(path: &Path) -> Option<String> {
    use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW};
    let wide = to_wide(&path.to_string_lossy());
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(wide.as_ptr()), Some(0), size, data.as_mut_ptr() as *mut core::ffi::c_void).ok()?;
        let mut info: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        let root = to_wide("\\");
        if !VerQueryValueW(data.as_ptr() as *const core::ffi::c_void, PCWSTR(root.as_ptr()), &mut info, &mut len).as_bool() || info.is_null() || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>() {
            return None;
        }
        let fixed = &*(info as *const VS_FIXEDFILEINFO);
        Some(format!("{}.{}.{}.{}", fixed.dwFileVersionMS >> 16, fixed.dwFileVersionMS & 0xFFFF, fixed.dwFileVersionLS >> 16, fixed.dwFileVersionLS & 0xFFFF))
    }
}
